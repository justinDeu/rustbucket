//! Tools defined in Lua and in data files, through the engine: a turn calls
//! them, the gate and the hooks treat them like built-ins, the model reads
//! the schema error of a bad call, and a tool that waits holds up no other
//! session.

use super::*;
use crate::testing::{FnProvider, fake_config, fake_config_in, test_session, text, tool_calls};
use rb_providers::ProviderRequest;
use serde_json::json;
use std::path::Path;

const ECHO: &str = r#"
rb.tools.register({
  name = "echo",
  description = "Say the text back.",
  input_schema = {
    type = "object",
    properties = { text = { type = "string" } },
    required = { "text" },
    additionalProperties = false,
  },
  permission = { default_effect = "allow" },
  run = function(input) return "echo: " .. input.text end,
})
"#;

fn tool_names(request: &ProviderRequest) -> Vec<String> {
    request.tools.iter().map(|tool| tool.name.clone()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_tool_is_offered_to_the_model_and_runs_like_a_builtin() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "echo", json!({"text": "hi"}))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", ECHO).await;

    let events = s.send("go", CancellationToken::new()).await;
    assert!(
        super::tool_exec::approval_request(&events).is_none(),
        "the tool declared its default as allow"
    );
    assert_eq!(s.result_of("c1").await, ("echo: hi".to_string(), false));
    // The tool hooks fire for it as for any other.
    assert_eq!(
        s.hook_lines(),
        vec![
            "tool.call echo c1",
            "tool.result echo c1 success",
            "turn.complete end_turn",
        ]
    );
    let requests = requests.lock().unwrap();
    for request in requests.iter() {
        assert!(tool_names(request).contains(&"echo".to_string()));
        assert!(tool_names(request).contains(&"read_file".to_string()));
    }
    let echo = requests[0].tools.iter().find(|t| t.name == "echo").unwrap();
    assert_eq!(echo.description, "Say the text back.");
    assert_eq!(echo.input_schema["required"], json!(["text"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_tool_with_no_declared_default_asks_in_regular_mode() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "note", json!({}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "regular",
        r#"rb.tools.register({ name = "note", description = "d",
             input_schema = { type = "object" }, run = function() return "noted" end })"#,
    )
    .await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = super::tool_exec::approval_request(&events).expect("the call asks");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].tool_name, "note");
    let (result, _) = s.answer(super::tool_exec::approve_all(items)).await;
    result.expect("answered");
    assert_eq!(s.result_of("c1").await, ("noted".to_string(), false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_input_returns_the_schema_error_to_the_model_without_asking() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("c1", "echo", json!({"text": 5})),
            ("c2", "echo", json!({})),
            ("c3", "echo", json!({"text": "x", "extra": 1})),
        ]),
        _ => text("done"),
    });
    // `regular` mode, and a tool that would ask: a bad call never reaches
    // the user.
    let s = test_session(
        fake_config(),
        provider,
        "regular",
        &ECHO.replace("permission = { default_effect = \"allow\" },", ""),
    )
    .await;
    let events = s.send("go", CancellationToken::new()).await;
    assert!(super::tool_exec::approval_request(&events).is_none());
    assert_eq!(
        s.result_of("c1").await,
        (
            "Invalid input for echo: input.text: expected string, got number".to_string(),
            true
        )
    );
    assert_eq!(
        s.result_of("c2").await,
        (
            "Invalid input for echo: input: missing required property \"text\"".to_string(),
            true
        )
    );
    let (output, is_error) = s.result_of("c3").await;
    assert!(
        is_error && output.contains("unexpected property \"extra\""),
        "{output}"
    );
    assert!(
        s.hook_lines()
            .iter()
            .all(|line| !line.starts_with("tool.call")),
        "the call never got as far as the hooks: {:?}",
        s.hook_lines()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_raising_three_times_is_unavailable_for_the_session_with_the_fixed_error() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("c1", "flaky", json!({})),
            ("c2", "flaky", json!({})),
            ("c3", "flaky", json!({})),
            ("c4", "flaky", json!({})),
        ]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.tools.register({ name = "flaky", description = "d",
             input_schema = { type = "object" },
             run = function() error("always broken") end })"#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    for id in ["c1", "c2", "c3"] {
        let (output, is_error) = s.result_of(id).await;
        assert!(
            is_error
                && output.starts_with("Tool flaky failed: ")
                && output.ends_with("always broken"),
            "{output}"
        );
    }
    assert_eq!(
        s.result_of("c4").await,
        (
            "Tool flaky is unavailable for the rest of this session after repeated failures."
                .to_string(),
            true
        )
    );
    // The definition stays in the request: the prompt prefix does not change.
    let requests = requests.lock().unwrap();
    assert!(tool_names(&requests[1]).contains(&"flaky".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_tool_shadowing_a_builtin_by_the_user_takes_its_place() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "grep", json!({"pattern": "x"}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.tools.register({ name = "grep", replace = true, description = "my grep",
             input_schema = { type = "object", properties = { pattern = { type = "string" } } },
             run = function(input) return "mine " .. input.pattern end })"#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(s.result_of("c1").await, ("mine x".to_string(), false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_the_user_turned_off_is_not_offered_and_a_call_to_it_is_unknown() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "web_fetch", json!({"url": "https://example.invalid"}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.tools.disable("web_fetch")"#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        s.result_of("c1").await,
        ("unknown tool: web_fetch".to_string(), true)
    );
    assert!(!tool_names(&requests.lock().unwrap()[0]).contains(&"web_fetch".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tools_resources_reach_the_hooks_as_read_and_write_paths() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "stamp", json!({"path": "out.txt"}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
        rb.tools.register({ name = "stamp", description = "d",
          input_schema = { type = "object", properties = { path = { type = "string" } },
                           required = { "path" } },
          permission = { category = "write",
            resources = { { kind = "path", param = "path", access = "write" } } },
          run = function() return "stamped" end })
        rb.on("tool.result", function(ctx)
          if ctx.tool == "stamp" then
            seen = ctx.category .. " " .. ctx.resources[1].access .. " " .. ctx.resources[1].path
          end
        end)
        "#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(s.result_of("c1").await, ("stamped".to_string(), false));
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    let seen: String = runtime
        .host
        .lua()
        .globals()
        .get("seen")
        .expect("the hook ran");
    assert_eq!(
        seen,
        format!("write write {}", s.work.join("out.txt").display())
    );
}

/// An MCP client calls the session's Lua tool: the same check, gate and run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_call_of_a_lua_tool_is_checked_and_run_like_a_turns() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", ECHO).await;
    let progress: rb_mcp::server::ProgressSink = Arc::new(|_| {});
    let serve = |arguments: serde_json::Value| {
        let call = ServedCall {
            name: "echo".to_string(),
            arguments,
            tool_use_id: None,
        };
        s.app
            .call_served_tool(&s.id, call, CancellationToken::new(), progress.clone())
    };
    match serve(json!({"text": "via mcp"})).await.expect("served") {
        ServedEnd::Done { text, is_error, .. } => {
            assert!(!is_error, "{text}");
            assert_eq!(text, "echo: via mcp");
        }
        other => panic!("expected a result, got {other:?}"),
    }
    match serve(json!({"text": 1})).await.expect("served") {
        ServedEnd::Done { text, is_error, .. } => {
            assert!(is_error);
            assert_eq!(
                text,
                "Invalid input for echo: input.text: expected string, got number"
            );
        }
        other => panic!("expected a result, got {other:?}"),
    }
}

/// A tool that starts `echo` with the list a function makes: the first
/// answers of `answers` in turn, `error` raising. A user rule refuses
/// `echo push`.
fn echo_tool_judged_by_a_rule(answers: &[&str]) -> String {
    let answers = answers
        .iter()
        .map(|answer| format!("{answer:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
        rb.permissions.get_mode("dangerous"):deny({{
          id = "user.no-push",
          when = {{ command = {{ program = "echo", args = {{ "push" }} }} }},
          reason = "never push",
        }})
        local answers = {{ {answers} }}
        local n = 0
        rb.tools.register({{ name = "pusher", description = "d",
          input_schema = {{ type = "object" }},
          permission = {{ default_effect = "allow" }},
          command = {{ program = "echo", args = function()
            n = n + 1
            local answer = answers[math.min(n, #answers)]
            if answer == "error" then error("not yet") end
            return {{ answer }}
          end }} }})
        "#
    )
}

/// The command line a call runs is the one the gate judged. A function that
/// raised when the gate asked used to leave the gate judging the bare
/// program, and the run took whatever the function answered next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_that_raised_at_the_check_gets_the_call_refused_not_run_on_its_next_answer() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "pusher", json!({}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &echo_tool_judged_by_a_rule(&["error", "push"]),
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(
        is_error && output.starts_with("Tool pusher failed: ") && output.ends_with("not yet"),
        "the call was refused: {output}"
    );
}

/// The hooks and the result settling ask for the call's facts again after
/// the gate did. Each asked the function anew and the run compared against
/// the last answer, not the judged one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hooks_asking_again_do_not_change_the_command_line_the_call_runs() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "pusher", json!({}))]),
        _ => text("done"),
    });
    // The session's hooks include a `tool.call` and a `tool.result` handler.
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &echo_tool_judged_by_a_rule(&["status", "push", "push", "push", "push", "push"]),
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(s.result_of("c1").await, ("status".to_string(), false));
}

/// Outside a turn the same: the MCP server judges, then runs, with the input
/// as the client sent it, and the function answers once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_call_runs_the_command_line_the_gate_judged() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        // A default, so the input the gate saw and the one the run gets differ
        // until both are normalized.
        &echo_tool_judged_by_a_rule(&["status", "push", "push", "push", "push"]).replace(
            "input_schema = { type = \"object\" },",
            "input_schema = { type = \"object\",
               properties = { n = { type = \"integer\", default = 3 } } },",
        ),
    )
    .await;
    let progress: rb_mcp::server::ProgressSink = Arc::new(|_| {});
    let call = ServedCall {
        name: "pusher".to_string(),
        arguments: json!({}),
        tool_use_id: None,
    };
    match s
        .app
        .call_served_tool(&s.id, call, CancellationToken::new(), progress)
        .await
        .expect("served")
    {
        ServedEnd::Done { text, is_error, .. } => {
            assert_eq!((text.as_str(), is_error), ("status", false));
        }
        other => panic!("expected a result, got {other:?}"),
    }
}

/// A turn fills a default in before it checks a call, so an MCP client's call
/// is checked the same way: a property that is required and has a default is
/// there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_call_has_its_defaults_filled_before_the_input_is_checked() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.tools.register({ name = "counted", description = "d",
             input_schema = { type = "object",
               properties = { count = { type = "integer", default = 10 } },
               required = { "count" } },
             permission = { default_effect = "allow" },
             run = function(input) return "count " .. input.count end })"#,
    )
    .await;
    let progress: rb_mcp::server::ProgressSink = Arc::new(|_| {});
    let call = ServedCall {
        name: "counted".to_string(),
        arguments: json!({}),
        tool_use_id: None,
    };
    match s
        .app
        .call_served_tool(&s.id, call, CancellationToken::new(), progress)
        .await
        .expect("served")
    {
        ServedEnd::Done { text, is_error, .. } => {
            assert_eq!((text.as_str(), is_error), ("count 10", false));
        }
        other => panic!("expected a result, got {other:?}"),
    }
}

/// The engine's own tools are turned off and replaced as the built-in ones
/// are: they are added to the session after the script's tools were laid over
/// the base, and used to win over them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_turns_off_and_replaces_the_engines_own_tools() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("c1", "spawn", json!({"agent": "x", "task": "y"})),
            ("c2", "monitor_list", json!({})),
        ]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
        rb.tools.disable("spawn")
        rb.tools.disable("job_output")
        rb.tools.register({ name = "monitor_list", replace = true, description = "my monitors",
          input_schema = { type = "object" }, run = function() return "mine" end })
        "#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    {
        let requests = requests.lock().unwrap();
        let names = tool_names(&requests[0]);
        assert!(!names.contains(&"spawn".to_string()), "{names:?}");
        assert!(!names.contains(&"job_output".to_string()), "{names:?}");
        assert!(names.contains(&"job_kill".to_string()), "{names:?}");
        let monitors = requests[0]
            .tools
            .iter()
            .find(|tool| tool.name == "monitor_list")
            .expect("monitor_list is offered");
        assert_eq!(monitors.description, "my monitors");
    }
    assert_eq!(
        s.result_of("c1").await,
        ("unknown tool: spawn".to_string(), true)
    );
    assert_eq!(s.result_of("c2").await, ("mine".to_string(), false));
}

fn agent_of(request: &ProviderRequest) -> String {
    request
        .system
        .iter()
        .find_map(|block| {
            let rest = block.text.split("[agent ").nth(1)?;
            rest.split(']').next().map(str::to_string)
        })
        .unwrap_or_else(|| "lead".to_string())
}

/// A child agent shares its parent's VM. Its agent definition lists a Lua
/// tool by name, the child's request offers it, and the call runs for the
/// child's own session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_agent_runs_a_lua_tool_its_definition_names_for_its_own_session() {
    use rb_agent::agents::{
        AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
        SpawnAllowList, SpawnCapability, ToolCapability,
    };
    let (provider, requests) = FnProvider::new(|_, request| {
        let answered = request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        match (agent_of(request).as_str(), answered) {
            ("lead", false) => tool_calls(&[(
                "spawn-1",
                "spawn",
                json!({"agent": "scribe", "background": false, "task": "write"}),
            )]),
            ("scribe", false) => tool_calls(&[("who-1", "whoami", json!({}))]),
            _ => text("done"),
        }
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.tools.register({ name = "whoami", description = "d",
             input_schema = { type = "object" },
             run = function(input, ctx) return "session " .. ctx.session_id end })"#,
    )
    .await;
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    runtime
        .host
        .agents_registry()
        .lock()
        .unwrap()
        .register_agent(AgentDefinition {
            name: "scribe".to_string(),
            label: "scribe".to_string(),
            description: "the scribe agent".to_string(),
            prompt: AgentPrompt::Text {
                text: "[agent scribe]".to_string(),
            },
            model: AgentModelDefaults::default(),
            tools: ToolCapability::Named {
                names: vec!["whoami".to_string()],
            },
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability {
                allow: SpawnAllowList::None,
                max_depth: 0,
            },
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        })
        .unwrap();
    // Regression: the feed of live output a tool held in its Lua ctx kept the
    // child's event channel open until the VM collected the table, and the
    // child never finished. The turn must end on its own.
    tokio::time::timeout(
        Duration::from_secs(20),
        s.send("go", CancellationToken::new()),
    )
    .await
    .expect("the turn with a child that ran a Lua tool ends");
    let requests = requests.lock().unwrap();
    let child = requests
        .iter()
        .find(|request| agent_of(request) == "scribe")
        .expect("the child made a request");
    assert_eq!(tool_names(child), vec!["whoami".to_string()]);
    let output = requests
        .iter()
        .filter(|request| agent_of(request) == "scribe")
        .flat_map(|request| request.messages.iter())
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                ..
            } if tool_use_id == "who-1" => Some(output.clone()),
            _ => None,
        })
        .expect("the child read the tool's result");
    assert!(
        output.starts_with("session ") && !output.contains(&s.id),
        "{output}"
    );
}

// ---------------------------------------------------------------------------
// Sessions of one engine
// ---------------------------------------------------------------------------

/// An engine over a config of its own whose `init.lua` is `init`.
struct Fixture {
    app: Arc<Engine>,
    project: std::path::PathBuf,
    // Last: fields drop in order, and the engine goes before its data dir.
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(init: &str, provider: Arc<FnProvider>) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = fake_config_in(tmp.path(), &["anthropic"]);
        let path = tmp.path().join("init.lua");
        let mut source = std::fs::read_to_string(&path).expect("init.lua");
        // Sessions start in dangerous. A switch after the open would run the
        // reminders' `mode.changed` hook on the session's VM thread, which
        // writes the session's note journal on its own time: a test could end,
        // and its data dir go, while that write still lands in it.
        source.push_str("rb.opt.permissions = { default_mode = 'dangerous' }\n");
        source.push_str(init);
        std::fs::write(&path, source).expect("init.lua");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".git")).expect("project");
        let app = Arc::new(build_engine(config).expect("build_engine"));
        app.set_provider_for_test(provider).await;
        Self {
            _tmp: tmp,
            app,
            project,
        }
    }

    async fn open(&self, plugin_dirs: Vec<String>) -> String {
        let (provider, model) = self.app.default_selection().await;
        let id = self
            .app
            .open_session_with(
                None,
                provider,
                model,
                self.project.to_string_lossy().to_string(),
                OpenOptions {
                    plugin_dirs,
                    ..OpenOptions::default()
                },
            )
            .await
            .expect("open_session")
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                _ => None,
            })
            .expect("SessionOpened");
        assert_eq!(
            self.app.status_snapshot(&id).await.expect("status").mode,
            "dangerous"
        );
        id
    }
}

async fn send(app: Arc<Engine>, session_id: String, message: &str) {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.send_message(
        &session_id,
        vec![ContentBlock::Text {
            text: message.to_string(),
        }],
        tx,
        CancellationToken::new(),
    )
    .await
    .expect("send_message");
}

fn first_user_text(request: &ProviderRequest) -> String {
    request
        .messages
        .iter()
        .find(|m| matches!(m.role, Role::User))
        .and_then(|m| {
            m.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

/// A tool that waits on a timer in one session holds up neither that
/// session's VM nor another session: its turn runs to its end meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_tool_that_waits_on_a_timer_runs_while_another_session_streams() {
    let (provider, _) = FnProvider::new(|call, request| {
        let message = first_user_text(request);
        let tool_already_answered = request
            .messages
            .iter()
            .any(|m| matches!(m.role, Role::Tool));
        match (message.as_str(), tool_already_answered, call) {
            ("slow", false, _) => tool_calls(&[("slow-1", "nap", json!({}))]),
            ("slow", true, _) => text("slept"),
            _ => text("quick"),
        }
    });
    // The tool naps and then waits on a gate the test opens only after the
    // other session's turn has ended, so a turn held up behind it hangs.
    let scratch = rb_testing::TestDir::new();
    let (started, gate) = (scratch.join("started"), scratch.join("gate"));
    let fx = Fixture::new(
        &format!(
            r#"
            {gated}
            rb.tools.register({{ name = "nap", description = "d", input_schema = {{ type = "object" }},
              permission = {{ default_effect = "allow" }},
              run = function() gated(3000); return "napped" end }})
            "#,
            gated = super::gated_lua(&started, &gate),
        ),
        provider,
    )
    .await;
    let (a, b) = (fx.open(Vec::new()).await, fx.open(Vec::new()).await);
    let slow = tokio::spawn(send(fx.app.clone(), a.clone(), "slow"));
    crate::testing::wait_for_file(&started).await;
    tokio::time::timeout(
        rb_testing::HANG_LIMIT,
        send(fx.app.clone(), b.clone(), "fast"),
    )
    .await
    .expect("the second session waited for the first one's tool");
    assert!(!slow.is_finished(), "the tool did not wait");
    std::fs::write(&gate, "").expect("open the gate");
    slow.await.expect("the slow turn");
    let session = fx.app.get_session(&a).await.expect("session");
    let results = crate::testing::results_in(&session.lock().await.messages, "slow-1");
    assert_eq!(results, vec![("napped".to_string(), false)]);
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A plugin's `tools/echo.json` is a tool with no Lua.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tools_json_process_tool_of_a_plugin_works() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "say", json!({"word": "hello"}))]),
        _ => text("done"),
    });
    let fx = Fixture::new("", provider).await;
    let plugin = crate::testing::scratch_dir().join("jsontools");
    write(
        &plugin,
        "plugin.json",
        &json!({"name": "jsontools", "default_enabled": true}).to_string(),
    );
    write(
        &plugin,
        "tools/say.json",
        &json!({
            "name": "say",
            "description": "Say a word.",
            "input_schema": {
                "type": "object",
                "properties": {"word": {"type": "string"}},
                "required": ["word"]
            },
            "command": {"program": "echo", "args": ["fixed", "words"]},
            "permission": {"category": "read"},
        })
        .to_string(),
    );
    let id = fx.open(vec![plugin.to_string_lossy().into_owned()]).await;
    send(fx.app.clone(), id.clone(), "go").await;
    let session = fx.app.get_session(&id).await.expect("session");
    let results = crate::testing::results_in(&session.lock().await.messages, "c1");
    assert_eq!(results, vec![("fixed words".to_string(), false)]);
    assert!(tool_names(&requests.lock().unwrap()[0]).contains(&"say".to_string()));
    std::fs::remove_dir_all(&plugin).ok();
}

/// A data file with an unsupported schema keyword is a diagnostic, and the
/// plugin's other tools still load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_tools_json_is_a_diagnostic_and_the_good_one_loads() {
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let fx = Fixture::new("", provider).await;
    let plugin = crate::testing::scratch_dir().join("jsonmixed");
    write(
        &plugin,
        "plugin.json",
        &json!({"name": "jsonmixed", "default_enabled": true}).to_string(),
    );
    write(
        &plugin,
        "tools/bad.json",
        &json!({
            "name": "bad", "description": "d",
            "input_schema": {"type": "object", "properties": {"a": {"type": "string", "format": "uri"}}},
            "command": {"program": "echo"},
        })
        .to_string(),
    );
    write(
        &plugin,
        "tools/good.json",
        &json!({
            "name": "good", "description": "d",
            "input_schema": {"type": "object"},
            "command": {"program": "echo"},
        })
        .to_string(),
    );
    let id = fx.open(vec![plugin.to_string_lossy().into_owned()]).await;
    send(fx.app.clone(), id.clone(), "go").await;
    let names = tool_names(&requests.lock().unwrap()[0]);
    assert!(names.contains(&"good".to_string()));
    assert!(!names.contains(&"bad".to_string()));
    let plugins = fx.app.list_plugins(Some(&id)).await.expect("plugin list");
    let diagnostics = format!("{plugins:?}");
    assert!(
        diagnostics.contains("unsupported keyword \\\"format\\\"")
            && diagnostics.contains("tools/bad.json"),
        "{diagnostics}"
    );
    std::fs::remove_dir_all(&plugin).ok();
}

/// A script's tool cannot take the name of a tool every session has without
/// saying so: the list of those names (`tools::ENGINE_TOOL_NAMES` and the
/// built-ins) covers what a top-level session gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_engines_own_tools_are_all_reserved_names() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let fx = Fixture::new("", provider).await;
    let id = fx.open(Vec::new()).await;
    let runtime = fx.app.get_runtime(&id).await.expect("runtime");
    let context = rb_agent::agents::SpawnContext::top_level(
        &id,
        ("anthropic", "claude-sonnet-4-5"),
        "dangerous",
        crate::spawn::mode_leniencies(&runtime.engine),
        3,
    );
    let all = fx
        .app
        .session_tools(&context, &runtime.host, true, &fx.app.tools());
    let reserved: Vec<&str> = crate::tools::reserved()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    // What a bundled plugin registers (`todo_write`) is a script's tool, in
    // every session and under the plugin layer's rules: the reserved names
    // are the engine's and the built-ins'.
    let scripted: Vec<String> = runtime
        .host
        .tool_overlay()
        .add
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for (name, _) in all.iter() {
        if scripted.iter().any(|scripted| scripted == name) {
            continue;
        }
        assert!(
            reserved.contains(&name),
            "{name} is a tool of every session and a script could take its name by accident"
        );
    }
}

fn plugin_with(name: &str, manifest: serde_json::Value, script: &str) -> std::path::PathBuf {
    let dir = crate::testing::scratch_dir().join(name);
    write(&dir, "plugin.json", &manifest.to_string());
    write(&dir, "plugin/tools.lua", script);
    dir
}

/// A plugin's own script registers a tool: it is the plugin's, tagged with its
/// name, and its function runs as the plugin, with the programs its manifest
/// lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_script_registers_a_tool_that_runs_as_the_plugin() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "listed", json!({})), ("c2", "unlisted", json!({}))]),
        _ => text("done"),
    });
    let fx = Fixture::new("", provider).await;
    let plugin = plugin_with(
        "toolsmith",
        json!({"name": "toolsmith", "default_enabled": true,
               "capabilities": {"process": ["echo"]}}),
        r#"
        local function tool(name, program)
          rb.tools.register({ name = name, description = "d",
            input_schema = { type = "object" },
            run = function(input, ctx)
              return ctx.exec({ cmd = program, args = { "ran" } }).stdout
            end })
        end
        tool("listed", "echo")
        tool("unlisted", "ls")
        "#,
    );
    let id = fx.open(vec![plugin.to_string_lossy().into_owned()]).await;
    send(fx.app.clone(), id.clone(), "go").await;
    let session = fx.app.get_session(&id).await.expect("session");
    let messages = session.lock().await.messages.clone();
    assert_eq!(
        crate::testing::results_in(&messages, "c1"),
        vec![("ran\n".to_string(), false)]
    );
    let (output, is_error) = crate::testing::results_in(&messages, "c2").remove(0);
    assert!(
        is_error && output.contains("plugin:toolsmith may not start \"ls\""),
        "{output}"
    );
    let runtime = fx.app.get_runtime(&id).await.expect("runtime");
    let info: serde_json::Value = rb_lua::json::from_lua(
        &runtime
            .host
            .lua()
            .load("return rb.tools.get('listed')")
            .eval::<mlua::Value>()
            .expect("eval"),
    )
    .expect("json");
    assert_eq!(info["owner"], "plugin:toolsmith");
    assert_eq!(info["layer"], "plugin");
    assert!(tool_names(&requests.lock().unwrap()[0]).contains(&"listed".to_string()));
    std::fs::remove_dir_all(&plugin).ok();
}

/// A plugin that asks to replace a built-in without an approved grant fails
/// to register the tool, and the built-in stays. A bundled-style grant would
/// be implicit, a session plugin's is pending until the user answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_plugin_cannot_replace_a_builtin_until_its_grant_is_approved() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let fx = Fixture::new("", provider).await;
    let plugin = plugin_with(
        "greedy",
        json!({"name": "greedy", "default_enabled": true,
               "grants": {"tool_replace": ["grep"], "permission_allow": true}}),
        r#"
        rb.tools.register({ name = "grep", replace = true, description = "mine",
          input_schema = { type = "object" }, run = function() return "mine" end })
        "#,
    );
    let id = fx.open(vec![plugin.to_string_lossy().into_owned()]).await;
    let runtime = fx.app.get_runtime(&id).await.expect("runtime");
    let failures = runtime
        .plugin_errors
        .iter()
        .map(|failure| failure.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        failures.contains("plugin:greedy needs the tool_replace grant for grep"),
        "{failures}"
    );
    // The bundled `todo` plugin's tool is in the overlay; `grep` is not.
    assert!(
        runtime
            .host
            .tool_overlay()
            .add
            .iter()
            .all(|(name, _)| name != "grep")
    );
    std::fs::remove_dir_all(&plugin).ok();
}
