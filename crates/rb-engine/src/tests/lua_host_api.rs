//! The host bindings of `rb` through the engine: a script's exec wrapper
//! reaches the shell tool, a script's spawn backend runs a child through
//! `rb.process.spawn`, `rb.spawn.run` starts a child under the model's
//! limits, and `rb.model.complete` books what it used.

use super::*;
use crate::testing::{FnProvider, test_session, text, tool_calls};
use serde_json::json;

/// A tool a script defines, to run Lua in a callback of the session.
fn lua_tool(name: &str, body: &str) -> String {
    format!(
        r#"rb.tools.register({{
          name = "{name}", description = "d",
          input_schema = {{ type = "object" }},
          permission = {{ default_effect = "allow" }},
          run = function(input, ctx) {body} end,
        }})"#
    )
}

fn spawn_request(parent: &str, agent: &str, task: &str) -> rb_agent::agents::SpawnRequest {
    rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: parent.into(),
        agent: agent.into(),
        task: task.into(),
        cwd: scratch_dir(),
        title: None,
        mode_override: Some("dangerous".into()),
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_exec_wrapper_prefixes_the_shell_tools_argv() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "shell",
            json!({ "command": "echo \"tagged:$TAGGED fn:$FNWRAP tool:$WRAPPED_TOOL\"" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
        rb.exec.register_wrapper("tag", { prefix = { "env", "TAGGED=yes" } })
        rb.exec.register_wrapper("fn", function(spec)
          assert(spec.program == "env" or spec.program == "sh", spec.program)
          spec.env.WRAPPED_TOOL = spec.tool
          spec.program, spec.args = "env", { "FNWRAP=on", spec.program, table.unpack(spec.args) }
          return spec
        end, { purposes = { "tool" }, priority = 80 })
        "#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert!(output.contains("tagged:yes fn:on tool:shell"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_exec_wrapper_that_fails_keeps_the_shell_command_from_running() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "echo ran" }))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"rb.exec.register_wrapper("sandbox", function(spec) error("no container", 0) end)"#,
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("the exec wrapper sandbox failed: no container"),
        "{output}"
    );
    assert!(!output.contains("ran\n"));
}

const PROCESS_BACKEND: &str = r#"
rb.spawn.register_backend("proc", {
  description = "runs the child as a process",
  start = function(plan, ctx)
    local p = rb.process.spawn({
      cmd = "sh",
      args = { "-c", "echo child-of:" .. ctx.session_id .. ":" .. plan.agent .. ":" .. plan.task },
    })
    return {
      wait = function()
        local line = p:read_line()
        p:wait()
        return { text = line, usage = { input_tokens = 7, output_tokens = 3 } }
      end,
      cancel = function() p:kill() end,
    }
  end,
})
rb.spawn.set_default("proc")
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_spawn_backend_runs_a_child_through_rb_process_spawn() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", PROCESS_BACKEND).await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let result = s
        .app
        .clone()
        .spawn_child(spawn_request(&s.id, "worker", "hello"))
        .await
        .expect("the spawn runs");
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(result.output, format!("child-of:{}:worker:hello", s.id));
    assert_eq!(result.agent, "worker");
    // The child ran in no session of this engine.
    assert!(s.app.get_session(&result.child_session_id).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_model_spawns_through_a_lua_backend_and_the_hook_names_it() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "spawn",
            json!({ "agent": "worker", "background": false, "task": "go" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &format!(
            "{PROCESS_BACKEND}\nbackend_seen = nil\nrb.on('agent.spawn', function(ctx) backend_seen = ctx.backend end)"
        ),
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert!(
        output.contains(&format!("child-of:{}:worker:go", s.id)),
        "{output}"
    );
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    let seen: Option<String> = runtime.host.lua().globals().get("backend_seen").unwrap();
    assert_eq!(seen.as_deref(), Some("proc"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_backend_and_a_calls_backend_beat_the_default() {
    let (provider, _) = FnProvider::new(|_, _| text("in-process answer"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &format!(
            r#"{PROCESS_BACKEND}
            rb.spawn.register_backend("second", {{ start = function(plan)
              return {{ wait = function() return {{ text = "second ran " .. plan.agent }} end }}
            end }})
            rb.agents.register("pinned", {{ description = "d", prompt = "p", backend = "second" }})
            rb.agents.register("loose", {{ description = "d", prompt = "p" }})"#
        ),
    )
    .await;
    let pinned = s
        .app
        .clone()
        .spawn_child(spawn_request(&s.id, "pinned", "t"))
        .await
        .unwrap();
    assert_eq!(pinned.output, "second ran pinned");
    let loose = s
        .app
        .clone()
        .spawn_child(spawn_request(&s.id, "loose", "t"))
        .await
        .unwrap();
    assert_eq!(loose.output, format!("child-of:{}:loose:t", s.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_backend_that_fails_is_a_failed_child_and_a_cancel_reaches_it() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
        rb.spawn.register_backend("broken", { start = function() error("no capacity", 0) end })
        rb.spawn.register_backend("slow", { start = function(plan)
          return {
            wait = function()
              while not cancelled_by_engine do rb.async.sleep(20) end
              return { text = "stopped" }
            end,
            cancel = function() cancelled_by_engine = true end,
          }
        end })
        "#,
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let mut request = spawn_request(&s.id, "worker", "t");
    request.mode_override = None;
    let parent = s.app.top_level_spawn_context(&s.id).await.unwrap();
    let failed = s
        .app
        .clone()
        .spawn_foreground_on(
            &parent,
            request.clone(),
            CancellationToken::new(),
            Some("broken"),
        )
        .await
        .unwrap();
    assert!(failed.is_error);
    assert_eq!(
        failed.output,
        "the child agent could not start: no capacity"
    );

    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        stopper.cancel();
    });
    let stopped = s
        .app
        .clone()
        .spawn_foreground_on(&parent, request, cancel, Some("slow"))
        .await
        .unwrap();
    assert!(stopped.is_error, "{}", stopped.output);
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    let flag: Option<bool> = runtime
        .host
        .lua()
        .globals()
        .get("cancelled_by_engine")
        .unwrap();
    assert_eq!(flag, Some(true), "the backend's cancel ran");
}

/// A backend that runs its child without a session of its own cannot have
/// the child work in an isolated copy: the copy belongs to the child's
/// session, and nothing would keep it while the child runs. The spawn is
/// refused, and no copy is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_backend_cannot_run_a_child_in_an_isolated_workspace() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &format!(
            r#"{PROCESS_BACKEND}
            rb.agents.register("far", {{ description = "d", prompt = "p", backend = "proc" }})"#
        ),
    )
    .await;
    let mut request = spawn_request(&s.id, "far", "t");
    request.isolation = Some(rb_schema::session::SpawnIsolation::Worktree);
    let refused = s
        .app
        .clone()
        .spawn_child(request)
        .await
        .expect_err("the isolated spawn on a Lua backend is refused");
    let reason = format!("{refused:#}");
    assert!(
        reason.contains("proc")
            && reason.contains("runs its child without one")
            && reason.contains("Leave the backend out"),
        "{reason}"
    );
    let worktrees = s.app.paths_for_test().data_dir.join("agent-worktrees");
    let empty = std::fs::read_dir(&worktrees)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(true);
    assert!(empty, "no copy and no marker was made: {worktrees:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_spawn_run_starts_a_child_of_the_callbacks_session() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "delegate", json!({}))]),
        1 => text("child says hi"),
        _ => text("parent done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &lua_tool(
            "delegate",
            r#"local r = rb.spawn.run("worker", "say hi", { mode = "dangerous" })
               return r.text .. "|" .. tostring(r.is_error) .. "|" .. r.agent"#,
        ),
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert_eq!(output, "child says hi|false|worker");
    // The child's request is the second one and carries its task.
    let requests = requests.lock().unwrap();
    let task = format!("{:?}", requests[1].messages);
    assert!(task.contains("say hi"), "{task}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_spawn_run_is_held_to_the_same_limits_as_the_models_spawn() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "delegate", json!({}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &lua_tool(
            "delegate",
            r#"local ok, err = pcall(rb.spawn.run, "ghost", "x")
               return tostring(ok) .. "|" .. tostring(err)"#,
        ),
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let (output, _) = s.result_of("c1").await;
    assert!(output.starts_with("false|"), "{output}");
    assert!(output.contains("unknown agent"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_model_complete_asks_the_session_model_with_no_tools_and_books_the_usage() {
    let completion_usage = rb_schema::usage::Usage {
        input_tokens: 120,
        output_tokens: 30,
        ..Default::default()
    };
    let usage = completion_usage.clone();
    let (provider, requests) = FnProvider::new(move |call, request| match call {
        0 => tool_calls(&[("c1", "ask_model", json!({}))]),
        _ if request.tools.is_empty() => vec![
            rb_providers::ProviderEvent::TextDelta {
                text: "the completion".to_string(),
            },
            rb_providers::ProviderEvent::MessageStop {
                stop_reason: rb_providers::StopReason::EndTurn,
                usage: Some(usage.clone()),
            },
        ],
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &lua_tool(
            "ask_model",
            r#"local r = rb.model.complete({ prompt = "name a color", system = "one word", model = "session", max_tokens = 20 })
               return r.text .. "|" .. r.usage.input_tokens .. "|" .. r.usage.output_tokens .. "|" .. r.model"#,
        ),
    )
    .await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    bus.seed_status(rb_schema::status::StatusSnapshot::default());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert_eq!(output, "the completion|120|30|claude-sonnet-4-5");
    // The completion saw only what the script gave it: no tools, no history.
    {
        let requests = requests.lock().unwrap();
        let completion = requests
            .iter()
            .find(|r| r.tools.is_empty())
            .expect("the completion request");
        let sent = format!("{:?}", completion.messages);
        assert!(
            sent.contains("name a color") && !sent.contains("go"),
            "{sent}"
        );
        assert_eq!(completion.system.len(), 1);
        assert_eq!(completion.system[0].text, "one word");
        assert_eq!(completion.max_tokens, Some(20));
    }
    // The completion books spend after the turn releases the record. The
    // usage event still describes the conversation's context breakdown.
    let breakdown = tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        while let Some(message) = rx.recv().await {
            for event in message.to_server_events() {
                if let ServerEvent::UsageUpdated {
                    turn,
                    session_total,
                    breakdown,
                    ..
                } = event
                    && turn == completion_usage
                {
                    assert!(session_total.input_tokens >= completion_usage.input_tokens);
                    assert!(session_total.output_tokens >= completion_usage.output_tokens);
                    return breakdown.expect("the conversation's context breakdown");
                }
            }
        }
        panic!("the usage stream closed before booking");
    })
    .await
    .expect("booked plugin completion usage");
    assert_eq!(bus.status().unwrap().breakdown.as_ref(), Some(&breakdown));
    assert_eq!(s.handle.lock().await.context_breakdown, Some(breakdown));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_notify_reaches_the_clients_of_the_session() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "ping", json!({}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        &lua_tool(
            "ping",
            r#"rb.notify({ text = "from the tool", title = "ping", level = "warn", desktop = true }) return "sent""#,
        ),
    )
    .await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);
    s.send("go", CancellationToken::new()).await;
    let mut notice = None;
    while let Ok(message) = rx.try_recv() {
        for event in message.to_server_events() {
            if let ServerEvent::PluginNotice { .. } = &event {
                notice = Some(event);
            }
        }
    }
    match notice.expect("a notice was sent") {
        ServerEvent::PluginNotice {
            session_id,
            source,
            title,
            text,
            level,
            desktop,
        } => {
            assert_eq!(session_id.as_deref(), Some(s.id.as_str()));
            assert_eq!(source, "user");
            assert_eq!(title.as_deref(), Some("ping"));
            assert_eq!(text, "from the tool");
            assert_eq!(level, rb_ipc::NoticeLevel::Warn);
            assert!(desktop);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_exec_wrapper_reaches_a_command_hook_of_init_lua() {
    let out = TestDir::new();
    let marker = out.path().join("hook.out");
    let config = fake_config();
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let command = format!("echo \"hook:$LUA_WRAPPED\" > {}", marker.display());
    let s = test_session(
        config,
        provider,
        "dangerous",
        &format!(
            r#"rb.exec.register_wrapper("mark", {{ env = {{ LUA_WRAPPED = "set-by-lua" }} }}, {{ purposes = {{ "hook" }} }})
rb.hooks.register_command({{ id = "mark", event = "turn.complete", command = {{ "sh", "-c", {command:?} }} }})"#
        ),
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&marker)
            && text.contains("hook:")
        {
            assert_eq!(text.trim(), "hook:set-by-lua");
            break;
        }
        assert!(
            started.elapsed() < rb_testing::HANG_LIMIT,
            "the hook never ran"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_backend_gets_the_plan_and_its_usage_reaches_the_finish_hook() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(
        fake_config(),
        provider,
        "dangerous",
        r#"
        rb.spawn.register_backend("inspect", { start = function(plan, ctx)
          local facts = table.concat({
            plan.agent, plan.task, plan.provider, plan.model, plan.mode,
            type(plan.tools),                          -- the agent's visible tools
            plan.lineage.parent_session_id == ctx.session_id and "parent-ok" or "parent-bad",
            #plan.lineage.chain,
            plan.lineage.depth,
            plan.child_session_id == ctx.child_session_id and "child-ok" or "child-bad",
            tostring(ctx.cancelled()),
          }, "|")
          return {
            wait = function()
              return { text = facts, usage = { input_tokens = 7, output_tokens = 3, cache_read_tokens = 2 } }
            end,
            events = function() return nil end,
          }
        end })
        rb.spawn.set_default("inspect")
        finished = nil
        rb.on("agent.finish", function(ctx) finished = ctx.usage.input_tokens .. "/" .. ctx.usage.output_tokens end)
        "#,
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let result = s
        .app
        .clone()
        .spawn_child(spawn_request(&s.id, "worker", "inspect me"))
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.output);
    let fields: Vec<&str> = result.output.split('|').collect();
    assert_eq!(fields[0], "worker");
    assert_eq!(fields[1], "inspect me");
    assert_eq!(fields[4], "dangerous", "{fields:?}");
    assert_eq!(fields[5], "table");
    assert_eq!(fields[6], "parent-ok");
    assert_eq!(fields[7], "1", "a top-level parent is its own root");
    assert_eq!(fields[8], "1");
    assert_eq!(fields[9], "child-ok");
    assert_eq!(fields[10], "false");
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    let started = Instant::now();
    loop {
        let finished: Option<String> = runtime.host.lua().globals().get("finished").unwrap();
        if let Some(finished) = finished {
            assert_eq!(finished, "7/3");
            break;
        }
        assert!(
            started.elapsed() < rb_testing::HANG_LIMIT,
            "agent.finish never fired"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// What `git config --get protocol.allow` prints in a process `rb.process.run`
/// starts for a tool of a session in `mode`: `never` when the guard that keeps
/// the repository's programs off is on.
async fn protocol_allow_seen_by_rb_process(mode: &str) -> String {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "probe", json!({}))]),
        _ => text("done"),
    });
    let s = test_session(
        fake_config(),
        provider,
        mode,
        &lua_tool(
            "probe",
            r#"
            local r = rb.process.run({ cmd = "sh", args = { "-c", "git config --get protocol.allow" } })
            return "allow=" .. r.stdout
            "#,
        ),
    )
    .await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    output
}

// Security-pass finding 8: in a mode where nobody approves shell calls, git
// runs none of the programs a repository's config names. `rb.process` is a
// process of the session like the shell tool's, so it gets the same guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_process_runs_git_without_the_repositorys_programs_in_plan_mode() {
    let plan = protocol_allow_seen_by_rb_process("plan").await;
    assert_eq!(plan.trim(), "allow=never", "{plan}");
    let allow = protocol_allow_seen_by_rb_process("dangerous").await;
    assert_eq!(allow.trim(), "allow=", "{allow}");
}

// A plugin's `$cwd` covers the directories `/add-dir` adds, and a reload
// keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_dir_reaches_the_lua_host_and_survives_a_reload() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let added = tempfile::tempdir().expect("tempdir");
    let added_path = std::fs::canonicalize(added.path()).unwrap();
    s.app
        .add_workspace_root(&s.id, &added_path.to_string_lossy())
        .await
        .expect("add the directory");
    let dirs = |app: &Arc<Engine>| {
        let app = app.clone();
        let id = s.id.clone();
        async move {
            let runtime = app.get_runtime(&id).await.expect("runtime");
            runtime
                .host
                .session_dirs(&id)
                .into_iter()
                .map(|dir| (dir.path, dir.writable))
                .collect::<Vec<_>>()
        }
    };
    let seen = dirs(&s.app).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1], (added_path.clone(), true));
    s.app.reload_permissions(&s.id).await.expect("reload");
    assert_eq!(dirs(&s.app).await, seen, "the fresh VM was not told again");
}
