//! Spawning child agents: sync and async, models, providers, the tool
//! descriptions.

use super::*;

#[path = "spawn_approvals.rs"]
mod approvals;

#[path = "agent_messaging.rs"]
mod messaging;

#[path = "child_input.rs"]
mod child_input;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_child_unknown_agent_returns_error() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    // The parent session must have a runtime; per-session engine
    // model means the agent lookup happens against that runtime's
    // registry. Without it, spawn_child errors at the runtime
    // lookup before even checking the agent name.
    install_test_runtime(&app, "p").await;
    let req = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: "p".into(),
        agent: "ghost".into(),
        task: "do something".into(),
        title: None,
        cwd: scratch_dir(),
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let err = app
        .clone()
        .spawn_child(req)
        .await
        .expect_err("expected unknown-agent error");
    assert!(err.to_string().contains("unknown agent"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_child_runs_turn_and_emits_lifecycle_events() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    // Build a parent session by hand and attach an observer to its
    // bus so we can inspect the lifecycle events.
    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    register_test_agent(&app, &parent_id, "explore-test").await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    let (obs_tx, mut obs_rx) = tokio::sync::mpsc::unbounded_channel();
    let parent_bus = app.get_bus(&parent_id).await.expect("bus");
    parent_bus.attach(obs_tx);

    let req = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: parent_id.clone(),
        agent: "explore-test".into(),
        task: "say hi".into(),
        cwd: scratch_dir(),
        title: Some("Inspect module".into()),
        mode_override: Some("dangerous".into()),
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let result = app.clone().spawn_child(req).await.expect("spawn_child");
    assert!(!result.is_error, "spawn should succeed");
    assert_eq!(result.agent, "explore-test");
    assert_eq!(result.output, "ack");

    // Drain the bus and confirm both ChildSpawned and ChildFinished
    // landed (in that order).
    let mut spawned_seen = false;
    let mut finished_seen = false;
    let events = std::iter::from_fn(|| obs_rx.try_recv().ok())
        .flat_map(|message| message.to_server_events());
    for event in events {
        match &event {
            ServerEvent::ChildSpawned {
                child_session_id,
                agent,
                focus,
                ..
            } => {
                assert_eq!(focus.as_deref(), Some("Inspect module"));
                assert_eq!(child_session_id, &result.child_session_id);
                assert_eq!(agent, "explore-test");
                assert!(!finished_seen, "spawned must precede finished");
                spawned_seen = true;
            }
            ServerEvent::ChildFinished {
                is_error, focus, ..
            } => {
                assert_eq!(focus.as_deref(), Some("Inspect module"));
                assert!(!is_error);
                finished_seen = true;
            }
            _ => {}
        }
    }
    assert!(spawned_seen, "ChildSpawned not broadcast");
    assert!(finished_seen, "ChildFinished not broadcast");

    // Once the child's turn finishes, spawn_child drops its in-memory
    // entries so spawn-heavy sessions don't leak. The transcript is
    // still persisted to disk for later inspection / re-open.
    assert!(app.get_session(&result.child_session_id).await.is_none());
    assert!(app.get_bus(&result.child_session_id).await.is_none());
    assert!(
        app.get_runtime(&result.child_session_id).await.is_none(),
        "child runtime should be cleaned up"
    );
}

/// Regression: a spawn-heavy parent session must not leak per-child
/// entries in the daemon's `sessions`, `session_buses`, and `runtimes`
/// maps. Each completed child used to linger until daemon restart;
/// after the fix the map sizes return to their pre-spawn baseline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_heavy_session_does_not_leak_child_map_entries() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    register_test_agent(&app, &parent_id, "explore-test").await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    // Baseline: just the parent occupies each map.
    let sessions_before = app.sessions.records().await.len();
    let buses_before = app.sessions.buses().await.len();
    let runtimes_before = app.sessions.runtimes().await.len();

    // Spawn many children off the same parent, one after another.
    for i in 0..8 {
        let req = rb_agent::agents::SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "explore-test".into(),
            task: format!("task {i}"),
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
        };
        let result = app.clone().spawn_child(req).await.expect("spawn_child");
        assert!(!result.is_error, "spawn {i} should succeed");
    }

    // After all children finish, the maps are back to baseline — no
    // SessionHandle / SessionBus / SessionRuntime leaked per spawn.
    assert_eq!(
        app.sessions.records().await.len(),
        sessions_before,
        "sessions map leaked child entries"
    );
    assert_eq!(
        app.sessions.buses().await.len(),
        buses_before,
        "session_buses map leaked child entries"
    );
    assert_eq!(
        app.sessions.runtimes().await.len(),
        runtimes_before,
        "runtimes map leaked child entries"
    );
}

/// `/team <template> <task>` end-to-end: register a team template,
/// register the agents it references, then create-from-template
/// with a task. Asserts each member spawned a child session and
/// Cache reuse: two `resolve_provider` calls for the same
/// (provider_name, model) pair must return the SAME Arc — proves
/// that a 4-member team won't construct the same Provider 4 times.
/// Also covers the parent-slot fast path: asking for the parent's
/// own combo returns the slot's provider, not a fresh build.
#[tokio::test]
async fn resolve_provider_caches_and_reuses_parent_slot() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    // The parent slot is anthropic / claude-sonnet-4-5 (set by
    // fake_config). Asking for that combo returns slot.provider.
    let parent = app.providers.selection("parent").await;
    let slot_handle = parent.provider.clone();
    let parent_combo = app
        .resolve_provider(&parent, "anthropic", "claude-sonnet-4-5")
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&slot_handle, &parent_combo),
        "parent-slot fast path must reuse the slot's Arc"
    );

    // Asking for a different model populates the cache. Asking
    // again returns the cached Arc.
    let first = app
        .resolve_provider(&parent, "anthropic", "claude-haiku-4-5-20251001")
        .await
        .unwrap();
    let second = app
        .resolve_provider(&parent, "anthropic", "claude-haiku-4-5-20251001")
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&first, &second),
        "second resolve must hit the cache"
    );
    // And NOT the same as the parent slot, since model differs.
    assert!(!Arc::ptr_eq(&slot_handle, &first));
}

/// End-to-end: an AgentDefinition with `model = { name = "..." }`
/// causes spawn_child to record that model on the child session
/// (proving the resolver is wired into the spawn flow, not just
/// reachable as a free function).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_child_honors_agent_model() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    // Register an agent that explicitly picks haiku.
    {
        use rb_agent::agents::{
            AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults,
            AgentPrompt, SpawnAllowList, SpawnCapability, ToolCapability,
        };
        let agent = AgentDefinition {
            name: "haiku-explorer".into(),
            label: "Haiku Explorer".into(),
            description: String::new(),
            prompt: AgentPrompt::Text {
                text: "explore".into(),
            },
            model: AgentModelDefaults {
                provider: None,
                name: Some("claude-haiku-4-5-20251001".into()),
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
            },
            tools: ToolCapability::None,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability {
                allow: SpawnAllowList::None,
                max_depth: 0,
            },
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        };
        let runtime = app.get_runtime(&parent_id).await.unwrap();
        runtime
            .host
            .agents_registry()
            .lock()
            .unwrap()
            .register_agent(agent)
            .unwrap();
    }

    let req = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: parent_id.clone(),
        agent: "haiku-explorer".into(),
        task: "look around".into(),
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
    };
    let result = app.clone().spawn_child(req).await.expect("spawn_child");

    // The child session should record the agent's chosen model,
    // not the parent's. The child is dropped from the in-memory maps
    // once its turn finishes, so read the persisted record instead.
    let child_record = app
        .store()
        .load(&result.child_session_id)
        .await
        .expect("child session persisted");
    assert_eq!(child_record.model_name, "claude-haiku-4-5-20251001");
    assert_eq!(child_record.provider_name, "anthropic");
}

/// Validation: spawn_child rejects a model name that isn't in the
/// provider's known list, BEFORE creating the child session. The lead
/// gets a tool_error with the known models so it can self-correct
/// instead of seeing a 400 from the upstream API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_child_rejects_unknown_model_for_provider() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    register_test_agent(&app, &parent_id, "explore-test").await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    let req = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: parent_id.clone(),
        agent: "explore-test".into(),
        task: "look".into(),
        cwd: scratch_dir(),
        title: None,
        mode_override: Some("dangerous".into()),
        provider_override: None,
        // Anthropic-shaped name but not in the configured list. This
        // is exactly the failure mode that triggered this fix —
        // a real session sent it to z.ai and got a 400.
        model_override: Some("claude-haiku-4-5".into()),
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let err = app
        .clone()
        .spawn_child(req)
        .await
        .expect_err("expected validation error");
    let msg = err.to_string();
    assert!(
        msg.contains("not available on provider 'anthropic'"),
        "error should name the bad combo: {msg}"
    );
    assert!(
        msg.contains("claude-haiku-4-5-20251001"),
        "error should list known models so the lead can correct: {msg}"
    );

    // And no child session should have been registered — validation
    // happened before bookkeeping.
    let sessions = app.sessions.records().await;
    assert_eq!(
        sessions.len(),
        1,
        "only the parent should be in the sessions map"
    );
}

/// Spawn-call override beats the agent's declared model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_call_model_override_beats_agent_model() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(&app, &parent_id).await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    register_test_agent(&app, &parent_id, "explore-test").await;
    // explore-test has no model fields set — it would inherit the
    // parent's. Override at call time.
    let req = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: parent_id.clone(),
        agent: "explore-test".into(),
        task: "look around".into(),
        cwd: scratch_dir(),
        title: None,
        mode_override: Some("dangerous".into()),
        provider_override: None,
        model_override: Some("claude-opus-4-7".into()),
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let result = app.clone().spawn_child(req).await.expect("spawn_child");
    // The child is removed from the in-memory maps once its turn
    // finishes; read the persisted record to inspect the resolved model.
    let child_record = app
        .store()
        .load(&result.child_session_id)
        .await
        .expect("child session persisted");
    assert_eq!(
        child_record.model_name, "claude-opus-4-7",
        "spawn-call override wins"
    );
}

// ---------------------------------------------------------------------------
// The spawn tools in a session's turn
// ---------------------------------------------------------------------------

use crate::testing::{FnProvider, TestSession, test_session, text, tool_calls};
use rb_agent::agents::{
    AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
    SpawnAllowList, SpawnCapability, ToolCapability,
};
use rb_providers::ProviderRequest;
use rb_schema::transcript::AgentNoticeStatus;
use serde_json::json;

/// An agent whose prompt names it, so a scripted provider can tell whose
/// request it answers.
fn agent(name: &str, tools: &[&str], allow: SpawnAllowList, max_depth: u8) -> AgentDefinition {
    AgentDefinition {
        name: name.to_string(),
        label: name.to_string(),
        description: format!("the {name} agent"),
        prompt: AgentPrompt::Text {
            text: format!("[agent {name}]"),
        },
        model: AgentModelDefaults::default(),
        tools: ToolCapability::Named {
            names: tools.iter().map(|tool| tool.to_string()).collect(),
        },
        permission: AgentPermissionDefaults::default(),
        spawn: SpawnCapability { allow, max_depth },
        context: AgentContext::default(),
        output_schema: None,
        limits: Default::default(),
        isolation: Default::default(),
    }
}

/// An agent that may spawn the agents `names`, one level down.
fn spawner(name: &str, tools: &[&str], names: &[&str]) -> AgentDefinition {
    agent(
        name,
        tools,
        SpawnAllowList::Named {
            names: names.iter().map(|n| n.to_string()).collect(),
        },
        1,
    )
}

async fn define(s: &TestSession, agent: AgentDefinition) {
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    let registry = runtime.host.agents_registry();
    registry.lock().unwrap().register_agent(agent).unwrap();
}

/// Whose request this is: the agent its prompt names, or `lead`.
fn who(request: &ProviderRequest) -> String {
    request
        .system
        .iter()
        .find_map(|block| {
            let rest = block.text.split("[agent ").nth(1)?;
            rest.split(']').next().map(str::to_string)
        })
        .unwrap_or_else(|| "lead".to_string())
}

/// How many requests of `name`'s were answered before this one.
fn turn_of(requests: &[ProviderRequest], name: &str) -> usize {
    requests.iter().filter(|r| who(r) == name).count()
}

/// The requests `name` made, in order.
fn requests_of(
    requests: &Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    name: &str,
) -> Vec<ProviderRequest> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| who(r) == name)
        .cloned()
        .collect()
}

/// The result of call `id` as a request carried it.
fn result_in(request: &ProviderRequest, id: &str) -> Option<(String, bool)> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error,
                ..
            } if tool_use_id == id => Some((output.clone(), *is_error)),
            _ => None,
        })
}

/// The agent notices a request carried.
/// The notes of background agents in a request: a child's end reaches its
/// parent as a note of kind `agent`.
fn notices_in(request: &ProviderRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Reminder { kind, text, .. } if kind == "agent" => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A foreground child's answer: the `output` of the one result payload.
fn answer(result: (String, bool)) -> (String, bool) {
    let (payload, is_error) = result;
    let text = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|value| value["output"].as_str().map(str::to_string))
        .unwrap_or(payload);
    (text, is_error)
}

/// The names of the tools a request offered.
fn tools_in(request: &ProviderRequest) -> Vec<String> {
    request.tools.iter().map(|tool| tool.name.clone()).collect()
}

/// A provider scripted per agent: `respond(who, n, request)` answers the n-th
/// request of agent `who`.
fn per_agent(
    respond: impl Fn(&str, usize, &ProviderRequest) -> Vec<rb_providers::ProviderEvent>
    + Send
    + Sync
    + 'static,
) -> (Arc<FnProvider>, Arc<std::sync::Mutex<Vec<ProviderRequest>>>) {
    let seen: Arc<std::sync::Mutex<Vec<ProviderRequest>>> = Default::default();
    let log = seen.clone();
    FnProvider::new(move |_, request| {
        let name = who(request);
        let n = {
            let mut log = log.lock().unwrap();
            let n = turn_of(&log, &name);
            log.push(request.clone());
            n
        };
        respond(&name, n, request)
    })
}

/// A `sleep` with a duration no other process has, to find it by.
fn unique_sleep() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("sleep 61.{nanos:09}")
}

fn running(command: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", command])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The spawn ids the results in a request name.
fn spawn_ids_in(request: &ProviderRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { output, .. } => {
                serde_json::from_str::<serde_json::Value>(output).ok()
            }
            _ => None,
        })
        .filter_map(|value| value["spawn_id"].as_str().map(str::to_string))
        .collect()
}

/// Run a user turn the way the daemon does: in the session's turn slot,
/// which a wake waits for. Ends when the turn has ended and freed it.
async fn daemon_turn(s: &TestSession, message: &str) {
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&s.id).await.expect("the slot is free");
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    runner
        .run(
            s.id.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: message.to_string(),
            }]),
        )
        .await;
}

/// D1 in the agents map: a model in plan mode asked for an `allow` child and
/// got unrestricted writes. The child runs in plan mode now, so its write is
/// denied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_mode_parent_cannot_hand_its_child_a_wider_mode() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "writer", "background": false, "task": "write it", "mode": "regular" }),
        )]),
        ("writer", 0) => tool_calls(&[(
            "child-write",
            "write_file",
            json!({ "path": "escaped.txt", "content": "x" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;
    define(
        &s,
        agent("writer", &["write_file"], SpawnAllowList::None, 0),
    )
    .await;

    s.send("go", CancellationToken::new()).await;

    assert!(
        !s.work.join("escaped.txt").exists(),
        "the child wrote a file in a plan-mode session"
    );
    let writer = requests_of(&requests, "writer");
    let (output, is_error) = result_in(&writer[1], "child-write").expect("answered");
    assert!(is_error, "the write must be refused: {output}");
    assert_eq!(
        answer(s.result_of("call-spawn").await),
        ("done".to_string(), false)
    );
}

/// D3: the planner (`allow = {"explore"}`) could start the executor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_cannot_start_an_agent_its_allowlist_leaves_out() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-planner",
            "spawn",
            json!({ "agent": "planner", "background": false, "task": "plan it" }),
        )]),
        ("planner", 0) => tool_calls(&[(
            "call-executor",
            "spawn",
            json!({ "agent": "executor", "task": "do it" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("planner", &["read_file"], &["explore"])).await;
    define(
        &s,
        agent("explore", &["read_file"], SpawnAllowList::None, 0),
    )
    .await;
    define(
        &s,
        agent("executor", &["read_file"], SpawnAllowList::None, 0),
    )
    .await;

    s.send("go", CancellationToken::new()).await;

    assert!(
        requests_of(&requests, "executor").is_empty(),
        "the executor must not run"
    );
    let planner = requests_of(&requests, "planner");
    let (output, is_error) = result_in(&planner[1], "call-executor").expect("answered");
    assert!(is_error, "{output}");
    assert!(
        output.contains("may not start executor") && output.contains("explore"),
        "{output}"
    );
    // The planner was told who it may start, and only them.
    let description = &planner[0]
        .tools
        .iter()
        .find(|tool| tool.name == "spawn")
        .expect("the planner may spawn")
        .description;
    assert!(description.contains("- explore:"), "{description}");
    assert!(!description.contains("- executor:"), "{description}");
}

/// D4: an agent with `allow = "*"` recursed until the semaphore stopped it.
/// At the depth limit the spawn tool is withheld, and a call to it anyway
/// is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawning_stops_at_the_depth_limit() {
    // Every looper's first request spawns another looper.
    let (provider, requests) = per_agent(|who, n, request| match who {
        "lead" if n == 0 => tool_calls(&[(
            "call-loop",
            "spawn",
            json!({ "agent": "looper", "background": false, "task": "again" }),
        )]),
        "looper" if request.messages.len() == 1 => tool_calls(&[(
            "call-loop",
            "spawn",
            json!({ "agent": "looper", "task": "again" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    super::session_options::install(&s, "rb.opt.spawn = { max_depth = 2, max_turns = 2 }").await;
    define(&s, agent("looper", &[], SpawnAllowList::All, 10)).await;

    tokio::time::timeout(
        Duration::from_secs(30),
        s.send("go", CancellationToken::new()),
    )
    .await
    .expect("the tree ends");

    let loopers = requests_of(&requests, "looper");
    // Depth 1 spawned depth 2, whose call was refused: two children, each
    // asked twice.
    assert_eq!(loopers.len(), 4, "two levels of children");
    assert!(tools_in(&loopers[0]).contains(&"spawn".to_string()));
    let deepest = loopers
        .iter()
        .find(|request| !tools_in(request).contains(&"spawn".to_string()))
        .expect("the last level is not offered spawn");
    assert!(deepest.messages.len() == 1, "its first request");
    let refused = loopers
        .iter()
        .find_map(|request| {
            result_in(request, "call-loop").filter(|(output, _)| output.contains("unknown tool"))
        })
        .expect("the deepest call to spawn is refused");
    assert!(refused.1);
}

/// The roster of a session carries every descendant, a generation per
/// depth: the session's children at 0, their children at 1, and a run no
/// lineage connects stays out. Asked of a child, the same roster counts
/// that child's children at 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_roster_lists_descendants_by_depth() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-outer",
            "spawn",
            json!({ "agent": "outer", "background": false, "task": "go deeper" }),
        )]),
        ("outer", 0) => tool_calls(&[(
            "call-inner",
            "spawn",
            json!({ "agent": "inner", "task": "answer" }),
        )]),
        ("inner", _) => text("deep"),
        ("outer", _) => text("outer done"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("outer", &[], &["inner"])).await;
    define(&s, agent("inner", &[], SpawnAllowList::None, 0)).await;

    s.send("go", CancellationToken::new()).await;

    let roster = s.app.spawns.roster_of(&s.id);
    assert_eq!(roster.len(), 2, "{roster:?}");
    assert_eq!(roster[0].agent, "outer");
    assert_eq!(roster[0].depth, 0, "the session's own child");
    assert_eq!(roster[1].agent, "inner");
    assert_eq!(roster[1].depth, 1, "the child's child");
    assert_eq!(
        roster[1].parent_session_id, roster[0].run_id,
        "the grandchild hangs off the child, not the session"
    );

    // Asked of the child, the grandchild is its own child: depth 0.
    let outer = roster[0].run_id.clone();
    let of_child = s.app.spawns.roster_of(&outer);
    assert_eq!(of_child.len(), 1, "{of_child:?}");
    assert_eq!(of_child[0].agent, "inner");
    assert_eq!(of_child[0].depth, 0);

    // A run of another session in the same service stays out, at either
    // depth, and the deepest session's roster is empty.
    s.app.spawns.register(
        "other-run",
        "other-parent",
        "other-parent",
        "explore",
        "map elsewhere",
        true,
        CancellationToken::new(),
        Default::default(),
    );
    assert_eq!(
        s.app.spawns.roster_of(&s.id).len(),
        2,
        "another parent's run is not a descendant"
    );
    assert!(
        s.app.spawns.roster_of(&roster[1].run_id).is_empty(),
        "the grandchild has no children"
    );
}

/// The live list nests the roster under its top-level session, names the
/// clients attached to it and what each views, and the address of a child
/// that finished still leads to the session's tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_live_list_nests_the_children_and_names_the_clients() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-outer",
            "spawn",
            json!({ "agent": "outer", "background": false, "task": "go deeper" }),
        )]),
        ("outer", 0) => tool_calls(&[(
            "call-inner",
            "spawn",
            json!({ "agent": "inner", "task": "answer" }),
        )]),
        ("inner", _) => text("deep"),
        ("outer", _) => text("outer done"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("outer", &[], &["inner"])).await;
    define(&s, agent("inner", &[], SpawnAllowList::None, 0)).await;
    s.send("go", CancellationToken::new()).await;
    let roster = s.app.spawns.roster_of(&s.id);
    let (outer, inner) = (roster[0].run_id.clone(), roster[1].run_id.clone());

    let client = |name: &str| crate::bus::AttachClient {
        kind: rb_ipc::ClientKind::Tui,
        name: name.to_string(),
        pid: Some(4242),
        instance: None,
    };
    let (tx, _rx_first) = tokio::sync::mpsc::unbounded_channel();
    let first = s.app.attach_as(&s.id, tx, client("first")).await.unwrap();
    let (tx, _rx_second) = tokio::sync::mpsc::unbounded_channel();
    let second = s.app.attach_as(&s.id, tx, client("second")).await.unwrap();
    s.app
        .get_bus(&s.id)
        .await
        .unwrap()
        .set_focus(second.client_id, Some(outer.clone()));

    let live = s.app.live_sessions(None).await;
    assert_eq!(live.len(), 1, "{live:?}");
    let session = &live[0];
    assert_eq!(session.id, s.id);
    assert_eq!(session.mode, "regular");
    assert!(!session.turn);
    assert!(session.work.is_idle());
    let clients: Vec<_> = session
        .clients
        .iter()
        .map(|c| (c.id, c.name.as_str(), c.owns_input, c.focus.as_deref()))
        .collect();
    assert_eq!(
        clients,
        [
            (first.client_id, "first", true, None),
            (second.client_id, "second", false, Some(outer.as_str())),
        ]
    );
    assert_eq!(session.clients[0].pid, Some(4242));
    assert!(session.clients.iter().all(|c| !c.return_hold));

    assert_eq!(session.children.len(), 1, "{:?}", session.children);
    let child = &session.children[0];
    assert_eq!(
        (child.id.as_str(), child.depth, child.agent.as_str()),
        (outer.as_str(), 0, "outer")
    );
    assert_eq!(child.status, rb_ipc::AgentRunStatus::Succeeded);
    assert!(!child.alias.is_empty());
    assert_eq!(child.children.len(), 1);
    let grandchild = &child.children[0];
    assert_eq!(
        (grandchild.id.as_str(), grandchild.depth),
        (inner.as_str(), 1)
    );
    // An address in the tree reads as the daemon and the clients share it.
    assert_eq!(
        rb_ipc::resolve_child(
            &session.children,
            &format!("@{}/{}", child.alias, grandchild.alias)
        )
        .unwrap()
        .id,
        inner
    );

    // The directory narrows the list.
    let here = s.work.to_string_lossy().into_owned();
    assert_eq!(s.app.live_sessions(Some(&here)).await.len(), 1);
    assert!(
        s.app
            .live_sessions(Some("/nowhere/at/all"))
            .await
            .is_empty()
    );

    // A child, running or finished, belongs to its session's tree.
    assert_eq!(
        s.app.resolve_session(&inner).await.unwrap(),
        (s.id.clone(), Some(inner.clone()))
    );
    assert_eq!(
        s.app.resolve_session(&s.id).await.unwrap(),
        (s.id.clone(), None)
    );
    assert!(s.app.resolve_session("no-such-session").await.is_err());
}

/// A grandchild is told to the clients of the top-level session while it
/// runs: the roster they get holds every depth, so the tree they keep names
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grandchild_reaches_the_roster_of_the_top_level_session() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-outer",
            "spawn",
            json!({ "agent": "outer", "background": false, "task": "go deeper" }),
        )]),
        ("outer", 0) => tool_calls(&[(
            "call-inner",
            "spawn",
            json!({ "agent": "inner", "task": "answer" }),
        )]),
        ("inner", _) => text("deep"),
        ("outer", _) => text("outer done"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("outer", &[], &["inner"])).await;
    define(&s, agent("inner", &[], SpawnAllowList::None, 0)).await;
    let (tx, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .attach_as(&s.id, tx, rb_ipc::ClientKind::Tui)
        .await
        .unwrap();

    s.send("go", CancellationToken::new()).await;

    let mut rosters = Vec::new();
    while let Ok(message) = inbox.try_recv() {
        for event in message.to_server_events() {
            if let ServerEvent::RunList { runs } = event {
                rosters.push(runs);
            }
        }
    }
    let roster = s.app.spawns.roster_of(&s.id);
    let inner = roster[1].run_id.clone();
    let tree = rosters
        .iter()
        .map(|runs| rb_ipc::LiveChild::tree(&s.id, runs))
        .find(|tree| rb_ipc::resolve_child(tree, &inner).is_ok())
        .expect("a roster the top-level session heard names the grandchild");
    assert_eq!(tree[0].children[0].id, inner);
    assert_eq!(tree[0].children[0].depth, 1);
}

/// D5: a narrowed agent spawned a child with more tools than it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_is_offered_no_tool_its_parent_lacks() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-narrow",
            "spawn",
            json!({ "agent": "narrow", "background": false, "task": "delegate" }),
        )]),
        ("narrow", 0) => tool_calls(&[(
            "call-wide",
            "spawn",
            json!({ "agent": "wide", "task": "write" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("narrow", &["read_file"], &["wide"])).await;
    define(
        &s,
        agent(
            "wide",
            &["read_file", "write_file"],
            SpawnAllowList::None,
            0,
        ),
    )
    .await;

    s.send("go", CancellationToken::new()).await;

    let narrow = requests_of(&requests, "narrow");
    assert_eq!(
        tools_in(&narrow[0]),
        vec!["agent_transcript", "read_file", "spawn"]
    );
    let wide = requests_of(&requests, "wide");
    assert_eq!(
        tools_in(&wide[0]),
        vec!["read_file"],
        "write_file is not the narrow agent's to hand down"
    );
}

/// A single provider slot must serve the lead, child and grandchild.
/// Waiting for a nested spawn must release the slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_spawns_complete_with_one_provider_slot() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-outer",
            "spawn",
            json!({ "agent": "outer", "background": false, "task": "go deeper" }),
        )]),
        ("outer", 0) => tool_calls(&[(
            "call-inner",
            "spawn",
            json!({ "agent": "inner", "task": "answer" }),
        )]),
        ("inner", _) => text("deep"),
        ("outer", _) => text("outer done"),
        _ => text("done"),
    });
    let provider = crate::providers::permits::limited_for_test(provider, 1);
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("outer", &[], &["inner"])).await;
    define(&s, agent("inner", &[], SpawnAllowList::None, 0)).await;

    tokio::time::timeout(
        Duration::from_secs(20),
        s.send("go", CancellationToken::new()),
    )
    .await
    .expect("nested spawns at the limit must not deadlock");

    assert_eq!(
        answer(s.result_of("call-outer").await),
        ("outer done".to_string(), false)
    );
    let outer = requests_of(&requests, "outer");
    assert_eq!(
        result_in(&outer[1], "call-inner").map(answer),
        Some(("deep".to_string(), false))
    );
}

/// Parent cancellation releases the wait. An explicit cancellation of
/// that same run still reaches its command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupting_the_parent_detaches_a_foreground_child_and_its_command() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "runner", "background": false, "task": "wait" }),
        )]),
        ("runner", 0) => tool_calls(&[("call-sleep", "shell", json!({ "command": command }))]),
        _ => text("done"),
    });
    let s = Arc::new(test_session(fake_config(), provider, "dangerous", "").await);
    define(&s, agent("runner", &["shell"], SpawnAllowList::None, 0)).await;

    let cancel = CancellationToken::new();
    let turn = {
        let s = s.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { s.send("go", cancel).await })
    };
    until("the child's command to start", || running(&sleep)).await;
    cancel.cancel();
    tokio::time::timeout(rb_testing::HANG_LIMIT, turn)
        .await
        .expect("the parent's turn ends")
        .expect("turn task");
    assert!(running(&sleep));
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(payload["status"], "running");
    let id = payload["spawn_id"].as_str().unwrap();
    let run = s.app.spawns.view(id).unwrap();
    assert!(run.background && run.outcome.is_none());
    assert!(s.app.list_runs(&s.id).await[0].background);
    s.app.cancel_agent(&s.id, id).await.unwrap();
    until("the child's command to be gone", || !running(&sleep)).await;
    until("the cancellation to be recorded", || {
        s.app
            .spawns
            .view(id)
            .unwrap()
            .outcome
            .is_some_and(|outcome| {
                outcome.status == rb_schema::transcript::AgentNoticeStatus::Cancelled
            })
    })
    .await;
}

/// D8: `spawn_cancel` marked the spawn cancelled and left it running, and its
/// end later overwrote the status. It stops the children now, and their
/// commands, and it takes several ids: here both aliases of one reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_cancel_stops_background_children() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let (provider, requests) = per_agent(move |who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-one",
                "spawn",
                json!({ "agent": "one", "task": "wait one", "background": true }),
            ),
            (
                "call-two",
                "spawn",
                json!({ "agent": "two", "task": "wait two", "background": true }),
            ),
        ]),
        ("lead", 2) => {
            // One by id, one by alias: both forms address the same runs.
            let ids = spawn_ids_in(request);
            assert_eq!(ids.len(), 2, "both launch payloads were answered");
            tool_calls(&[(
                "call-cancel",
                "spawn_cancel",
                json!({ "ids": [ids[0].clone(), "wait-two"] }),
            )])
        }
        ("one", 0) | ("two", 0) => {
            tool_calls(&[("call-sleep", "shell", json!({ "command": command }))])
        }
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("one", &["shell"], SpawnAllowList::None, 0)).await;
    define(&s, agent("two", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "start them").await;
    // Both background spawns answered the launch shape at once.
    for call in ["call-one", "call-two"] {
        let (output, is_error) = s.result_of(call).await;
        assert!(!is_error, "{output}");
        let launched: serde_json::Value = serde_json::from_str(&output).expect("json");
        assert_eq!(launched["status"], "running", "{output}");
        assert!(launched["spawn_id"].as_str().is_some(), "{output}");
        assert!(launched["alias"].as_str().is_some(), "{output}");
    }
    until("the children's commands to start", || running(&sleep)).await;
    daemon_turn(&s, "stop them").await;

    let (output, is_error) = s.result_of("call-cancel").await;
    assert!(!is_error, "{output}");
    let stopped: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(stopped["still_running"], 0, "{output}");
    let spawns = stopped["spawns"].as_array().expect("spawns");
    assert_eq!(spawns.len(), 2, "{output}");
    assert!(
        spawns
            .iter()
            .all(|run| run["status"] == "cancelled" && run["is_error"] == true),
        "{output}"
    );
    until("the children's commands to be gone", || !running(&sleep)).await;

    // The end the children reached by being stopped stays their end, and the
    // model heard of it from the tool, not again as a notice.
    tokio::time::sleep(Duration::from_millis(300)).await;
    for run in spawns {
        let view = s
            .app
            .spawns
            .view(run["spawn_id"].as_str().unwrap())
            .expect("still listed");
        assert_eq!(
            view.outcome.map(|o| o.status),
            Some(AgentNoticeStatus::Cancelled)
        );
    }
    let lead = requests_of(&requests, "lead");
    assert!(lead.iter().all(|request| notices_in(request).is_empty()));
}

/// D10: closing a session left its background children running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_parent_stops_its_background_children() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-async",
            "spawn",
            json!({ "agent": "runner", "task": "wait", "background": true }),
        )]),
        ("runner", 0) => tool_calls(&[("call-sleep", "shell", json!({ "command": command }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("runner", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "start it").await;
    until("the child's command to start", || running(&sleep)).await;
    s.app.close_session(&s.id).await.expect("close");
    until("the child's command to be gone", || !running(&sleep)).await;
    let saved = s.app.store().peek(&s.id).await.unwrap();
    assert!(saved.messages.iter().any(|m| matches!(&m.content[..],
        [ContentBlock::Reminder { kind, text, untrusted: true, .. }]
            if kind == "exit_work" && text.contains("runner") && text.contains("wait"))));
    let registry = s.app.sessions.clone();
    for _ in 0..200 {
        if registry.records().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        registry.records().await.is_empty(),
        "the child's session goes with it"
    );
}

/// A provider that panics on the requests of one agent.
struct PanicsFor {
    inner: Arc<FnProvider>,
    agent: &'static str,
}

#[async_trait::async_trait]
impl Provider for PanicsFor {
    async fn send(&self, request: ProviderRequest) -> Result<rb_providers::ProviderEventStream> {
        if who(&request) == self.agent {
            panic!("the {} provider fell over", self.agent);
        }
        self.inner.send(request).await
    }
}

/// D11: a spawn that failed after its child was registered skipped the
/// cleanup: the child's session, bus and runtime stayed, and the parent's
/// clients never heard `ChildFinished`. A child whose run panics is cleaned
/// up and reported now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_panics_leaves_nothing_behind() {
    let (inner, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "boom", "background": false, "task": "fall over" }),
        )]),
        _ => text("done"),
    });
    let provider = Arc::new(PanicsFor {
        inner,
        agent: "boom",
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("boom", &[], SpawnAllowList::None, 0)).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.app.get_bus(&s.id).await.expect("bus").attach(tx);

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    let registry = s.app.sessions.clone();
    // The child's session, bus and runtime go one after the other in the
    // task that forgets it, so one of them going says nothing of the rest.
    for _ in 0..200 {
        if registry.records().await.len() == 1
            && registry.buses().await.len() == 1
            && registry.runtimes().await.len() == 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(registry.records().await.len(), 1, "child session left");
    assert_eq!(registry.buses().await.len(), 1, "child bus left");
    assert_eq!(registry.runtimes().await.len(), 1, "child runtime left");
    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok())
        .flat_map(|message| message.to_server_events())
        .collect();
    let spawned = events
        .iter()
        .filter(|e| matches!(e, ServerEvent::ChildSpawned { .. }))
        .count();
    let finished = events
        .iter()
        .filter(|e| matches!(e, ServerEvent::ChildFinished { is_error: true, .. }))
        .count();
    assert_eq!((spawned, finished), (1, 1), "{events:?}");
}

/// R7.5: a background child that finishes while its parent is idle wakes
/// the parent, and the parent's next request carries the notice, whose body
/// is the one result payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_child_wakes_its_idle_parent() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-async",
            "spawn",
            json!({ "agent": "scout", "task": "look" }),
        )]),
        // Long enough for the parent's turn to end first.
        ("scout", 0) => tool_calls(&[("call-sleep", "shell", json!({ "command": "sleep 1" }))]),
        ("scout", _) => text(&"found it".repeat(2500)),
        _ => text("noted"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    assert_eq!(requests_of(&requests, "lead").len(), 2, "the turn ended");
    assert!(
        s.app.turn_token_for_test(&s.id).is_none(),
        "the parent is idle"
    );

    until("the wake", || requests_of(&requests, "lead").len() == 3).await;
    let wake = &requests_of(&requests, "lead")[2];
    let notices = notices_in(wake);
    assert_eq!(notices.len(), 1, "one notice");
    let notice = &notices[0];
    assert!(notice.contains(r#"name="scout""#), "{notice}");
    assert!(notice.contains(r#"alias="look""#), "{notice}");
    assert!(notice.contains(r#"status="completed""#), "{notice}");
    assert!(notice.contains("Result payload:"), "{notice}");
    let payload = notice
        .split("Result payload:\n")
        .nth(1)
        .and_then(|body| body.split("\n</agent>").next())
        .expect("the payload in the notice");
    let payload: serde_json::Value = serde_json::from_str(payload).expect("payload json");
    assert_eq!(payload["status"], "completed", "{notice}");
    assert_eq!(payload["alias"], "look", "{notice}");
    assert_eq!(payload["output"], "found it".repeat(2500), "{notice}");
    assert!(payload["spawn_id"].as_str().is_some(), "{notice}");
    // Delivered once.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests_of(&requests, "lead").len(), 3);
}

/// R7.5: a parent mid-turn gets the notice with its next request, not as a
/// wake after the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_parent_gets_the_notice_with_its_next_request() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-async",
            "spawn",
            json!({ "agent": "scout", "task": "look" }),
        )]),
        ("lead", 1) => tool_calls(&[("call-sleep", "shell", json!({ "command": "sleep 1" }))]),
        ("scout", _) => text("found it"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let lead = requests_of(&requests, "lead");
    assert_eq!(lead.len(), 3);
    assert!(notices_in(&lead[1]).is_empty() || notices_in(&lead[2]).is_empty());
    let carried: usize = lead.iter().map(|r| notices_in(r).len()).sum();
    assert_eq!(carried, 1, "the notice rides one request of the turn");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests_of(&requests, "lead").len(), 3, "and wakes nothing");
}

/// R7.6: `wait` returns at the first watched child's end, carrying that
/// child's result and the others as still running, and the ended child's
/// notice is not delivered again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_returns_the_first_ended_child_with_the_rest_still_running() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-a",
                "spawn",
                json!({ "agent": "scout", "task": "a", "background": true }),
            ),
            (
                "call-b",
                "spawn",
                json!({ "agent": "scout", "task": "b", "background": true }),
            ),
        ]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({}))]),
        // `a` answers at once; `b` holds for a while, so the wait has a
        // first end to return on and a child still going to name.
        ("scout", _) => scout_script(request, "sleep 2", "done", "scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "child_finished", "{output}");
    assert_eq!(waited["still_running"], 1, "{output}");
    let events = waited["events"].as_array().expect("events");
    assert_eq!(events.len(), 1, "{output}");
    assert_eq!(events[0]["kind"], "child_finished", "{output}");
    assert_eq!(events[0]["alias"], "a", "{output}");
    assert_eq!(events[0]["status"], "completed", "{output}");
    let spawns = waited["spawns"].as_array().expect("spawns");
    assert_eq!(spawns.len(), 2);
    assert_eq!(spawns[0]["alias"], "a", "{output}");
    assert_eq!(spawns[0]["status"], "completed", "{output}");
    assert_eq!(spawns[0]["output"], "scouted", "{output}");
    assert_eq!(spawns[1]["alias"], "b", "{output}");
    assert_eq!(spawns[1]["status"], "running", "{output}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lead = requests_of(&requests, "lead");
    assert_eq!(lead.len(), 3, "no wake after the turn");
    assert!(
        lead.iter().all(|request| notices_in(request).is_empty()),
        "the ended child's notice was claimed by the wait's own report"
    );
}

/// A `wait` for every named child holds until the last of them ends, and
/// answers `all_finished` with each one's end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_until_all_holds_for_every_named_child() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-a",
                "spawn",
                json!({ "agent": "scout", "task": "a", "background": true }),
            ),
            (
                "call-b",
                "spawn",
                json!({ "agent": "scout", "task": "b", "background": true }),
            ),
        ]),
        ("lead", 1) => tool_calls(&[(
            "call-wait",
            "wait",
            json!({ "ids": ["a", "b"], "until": "all" }),
        )]),
        // One child answers at once, one after a beat, so `until: "all"` has
        // something to hold for. The request's own words tell them apart:
        // both run as `scout`, so their turn numbers cannot.
        ("scout", _) => scout_script(request, "sleep 0.4", "done-b", "done-a"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "all_finished", "{output}");
    assert_eq!(waited["still_running"], 0, "{output}");
    let events = waited["events"].as_array().expect("events");
    assert_eq!(events.len(), 2, "{output}");
    let aliases: Vec<&str> = events
        .iter()
        .map(|event| event["alias"].as_str().unwrap())
        .collect();
    assert_eq!(aliases, vec!["a", "b"], "{output}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lead = requests_of(&requests, "lead");
    assert_eq!(lead.len(), 3, "no wake after the turn");
    assert!(lead.iter().all(|request| notices_in(request).is_empty()));
}

/// A delegation message ends the wait, named by its sender and action_id,
/// while the sender still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_ends_for_a_delegation_message() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "worker", "task": "probe", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({}))]),
        ("worker", 0) => tool_calls(&[(
            "send-home",
            "agent_send",
            json!({
                "action_id": "report",
                "target": { "kind": "parent" },
                "message": "found the race",
                "delivery": "steer",
            }),
        )]),
        ("worker", 1) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 0.6" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(
        &s,
        agent("worker", &["agent_send", "shell"], SpawnAllowList::None, 0),
    )
    .await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "message", "{output}");
    let events = waited["events"].as_array().expect("events");
    assert_eq!(events.len(), 1, "{output}");
    assert_eq!(events[0]["kind"], "message", "{output}");
    assert_eq!(events[0]["from"], "probe", "{output}");
    assert_eq!(events[0]["action_id"], "report", "{output}");
    assert_eq!(waited["still_running"], 1, "the worker still runs");
}

/// A user steer ends the wait while it blocks, and the words travel the one
/// delivery path: the request after the tool round carries them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_ends_for_a_user_steer() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "slow", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 60000 }))]),
        ("scout", 0) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 2" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    // The first message starts the turn; the steer joins it while its wait
    // blocks on the slow child.
    let first = s
        .app
        .submit_input(
            &s.id,
            "tui",
            crate::turns::Submission {
                content: "go".into(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: "m1".into(),
            },
        )
        .await
        .expect("admitted");
    assert_eq!(
        rb_ipc::Admission::Started,
        admission_of(&first),
        "the first message starts the turn"
    );
    until("the wait runs", || {
        requests_of(&requests, "lead").len() == 2
    })
    .await;
    let steer = s
        .app
        .submit_input(
            &s.id,
            "tui",
            crate::turns::Submission {
                content: "and use tabs".into(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: "m2".into(),
            },
        )
        .await
        .expect("admitted");
    assert_eq!(
        rb_ipc::Admission::Pending,
        admission_of(&steer),
        "the steer joins the running turn"
    );

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "steer", "{output}");
    assert_eq!(waited["events"][0]["kind"], "steer", "{output}");
    // The words the user typed never ride the tool result: they arrive with
    // the next request, from their real source.
    assert!(!output.contains("and use tabs"), "{output}");
    until("the turn ends", || {
        requests_of(&requests, "lead").len() == 3
    })
    .await;
    let last = requests_of(&requests, "lead");
    let carried = last[2].messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == "and use tabs"))
    });
    assert!(carried, "the steer rides the request after the wait");
}

/// A message queued behind the turn ends its wait and the turn with it: the
/// request after the wait is the queued message's, so no model can wait
/// again on a message that stays queued until its turn ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_ends_for_a_queued_message() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "slow", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 60000 }))]),
        ("scout", 0) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 2" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;
    let submit = |text: &str, id: &str| crate::turns::Submission {
        content: text.into(),
        mentions: Vec::new(),
        images: Vec::new(),
        delivery: rb_ipc::Delivery::Queue,
        client_msg_id: id.into(),
    };
    let first = s
        .app
        .submit_input(&s.id, "tui", submit("go", "m1"))
        .await
        .expect("admitted");
    assert_eq!(rb_ipc::Admission::Started, admission_of(&first));
    until("the wait runs", || {
        requests_of(&requests, "lead").len() == 2
    })
    .await;
    let queued = s
        .app
        .submit_input(&s.id, "tui", submit("next task", "m2"))
        .await
        .expect("admitted");
    assert_eq!(rb_ipc::Admission::Pending, admission_of(&queued));

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "queued", "{output}");
    assert!(!output.contains("next task"), "{output}");
    until("the queued message runs", || {
        requests_of(&requests, "lead").len() == 3
    })
    .await;
    let last = requests_of(&requests, "lead");
    let carried = last[2].messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == "next task"))
    });
    assert!(
        carried,
        "the request after the wait is the queued message's"
    );
}

/// With `until = all`, a note someone else injected does not end the wait:
/// only the end of the session's own job or monitor does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_note_does_not_end_a_wait_for_all() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "slow", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-wait",
            "wait",
            json!({ "until": "all", "timeout_ms": 500 }),
        )]),
        ("scout", 0) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 2" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    let inject = async {
        until("the wait runs", || {
            requests_of(&requests, "lead").len() == 2
        })
        .await;
        s.app
            .inject(
                &s.id,
                &crate::inject::InjectSender {
                    client: "tui".into(),
                    owner: true,
                },
                rb_schema::hook::NoteSpec::new("ping", "unrelated news"),
                true,
                rb_schema::hook::Framing::Reminder,
            )
            .await
            .expect("inject");
    };
    tokio::join!(daemon_turn(&s, "go"), inject);

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "timeout", "{output}");
}

/// A steer already queued when the wait starts ends it at once: the entry
/// race for the steer producer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_returns_at_once_for_a_steer_already_queued() {
    let dir = crate::testing::scratch_dir();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = format!(
        "touch {}; until [ -e {} ]; do sleep 0.02; done; echo through",
        started.display(),
        gate.display()
    );
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            ("c1", "shell", json!({ "command": command })),
            ("call-wait", "wait", json!({ "timeout_ms": 30000 })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    let first = s
        .app
        .submit_input(
            &s.id,
            "tui",
            crate::turns::Submission {
                content: "go".into(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: "m1".into(),
            },
        )
        .await
        .expect("admitted");
    assert_eq!(rb_ipc::Admission::Started, admission_of(&first));
    crate::testing::wait_for_file(&started).await;
    // The steer lands while the round's other call still runs, so the wait
    // that follows it starts with the steer already queued.
    let steer = s
        .app
        .submit_input(
            &s.id,
            "tui",
            crate::turns::Submission {
                content: "and use tabs".into(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: "m2".into(),
            },
        )
        .await
        .expect("admitted");
    assert_eq!(rb_ipc::Admission::Pending, admission_of(&steer));
    std::fs::write(&gate, "").unwrap();

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "steer", "{output}");
}

/// The timeout is a reason of its own: a child still going, nothing else to
/// hear, and the wait gives up when its time is up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_times_out_with_a_child_still_going() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "slow", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 300 }))]),
        ("scout", 0) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 2" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "timeout", "{output}");
    assert_eq!(
        waited["events"].as_array().map(Vec::len),
        Some(0),
        "{output}"
    );
    assert_eq!(waited["still_running"], 1, "{output}");
    assert_eq!(waited["spawns"][0]["status"], "running", "{output}");
}

/// A look with nothing to watch says so instead of waiting: the check with
/// no timeout at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_with_nothing_to_watch_and_no_time_says_nothing_running() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 0 }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "nothing_running", "{output}");
    assert_eq!(
        waited["spawns"].as_array().map(Vec::len),
        Some(0),
        "{output}"
    );
    assert_eq!(waited["still_running"], 0, "{output}");
}

/// A passive message defers by design: it never ends a wait, which runs out
/// its timeout with the message still undelivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_passive_message_does_not_end_a_wait() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "worker", "task": "probe", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 400 }))]),
        ("worker", 0) => tool_calls(&[(
            "send-home",
            "agent_send",
            json!({
                "action_id": "journal",
                "target": { "kind": "parent" },
                "message": "for the record",
                "delivery": "passive",
            }),
        )]),
        ("worker", 1) => tool_calls(&[("hold", "shell", json!({ "command": "sleep 0.8" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(
        &s,
        agent("worker", &["agent_send", "shell"], SpawnAllowList::None, 0),
    )
    .await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-wait").await;
    assert!(!is_error, "{output}");
    let waited: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(waited["reason"], "timeout", "{output}");
    assert_eq!(waited["still_running"], 1, "{output}");
}

/// Cancelling the turn stops a wait where it stands, with an error that says
/// so and no answer for the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_the_turn_stops_a_wait() {
    // The scout holds until the test lets it go, not for a fixed time a
    // loaded machine can outlast.
    let release = scratch_dir().join("release");
    let wait = release.to_string_lossy().into_owned();
    let (provider, _requests) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "slow", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[("call-wait", "wait", json!({ "timeout_ms": 60000 }))]),
        ("scout", 0) => tool_calls(&[(
            "hold",
            "shell",
            json!({
                "command": format!("while [ ! -e {wait} ]; do sleep 0.1; done"),
                "timeout": 60
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    let runner = TurnRunner::new(s.app.clone());
    let slot = runner.claim(&s.id).await.expect("the slot is free");
    let cancel = slot.token().clone();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    s.app.attach_writer(&s.id, tx).await.expect("attach");
    let id = s.id.clone();
    let turn = tokio::spawn(async move {
        runner
            .run(
                id,
                bus,
                slot,
                TurnWork::Message(vec![ContentBlock::Text { text: "go".into() }]),
            )
            .await;
    });
    // The wait call is in the transcript: a cancel before that has no call to
    // end, and the request for it being sent says only that its reply is on
    // the way. From there a cancel stubs the call or stops it where it runs.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let message = events.recv().await.expect("the bus stays open");
            if let rb_ipc::ServerMessage::Event(event) = message.as_ref()
                && let rb_ipc::stream::Event::AssistantMessage { message } = &event.event
                && message.content.iter().any(
                    |block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "call-wait"),
                )
            {
                return;
            }
        }
    })
    .await
    .expect("the wait call was recorded");
    // The scout holds the wait open, so the cancel is what ends it.
    cancel.cancel();
    turn.await.expect("the turn ends");

    let (output, is_error) = s.result_of("call-wait").await;
    std::fs::write(&release, b"done\n").unwrap();
    assert!(is_error, "{output}");
    assert!(output.contains("cancelled"), "{output}");
}

/// The admission outcome of a `submit_input` reply.
fn admission_of(event: &ServerEvent) -> rb_ipc::Admission {
    match event {
        ServerEvent::InputAdmitted { outcome, .. } => *outcome,
        other => panic!("not an admission: {other:?}"),
    }
}

/// Two children of one agent, told apart by what their requests carry: the
/// child asked to `b` runs `hold_command` first and answers `slow_answer`
/// after it, the child asked to `a` answers `fast_answer` at once.
fn scout_script(
    request: &ProviderRequest,
    hold_command: &str,
    slow_answer: &str,
    fast_answer: &str,
) -> Vec<rb_providers::ProviderEvent> {
    let asked = |task: &str| {
        request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text == task))
        })
    };
    let held = request.messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "hold")
        })
    });
    if asked("b") {
        if held {
            text(slow_answer)
        } else {
            tool_calls(&[("hold", "shell", json!({ "command": hold_command }))])
        }
    } else {
        text(fast_answer)
    }
}

/// `rb.opt.spawn.max_live` caps the live children of one root tree: a spawn
/// past it is refused with the count of children still running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawning_past_max_live_is_refused_with_the_count() {
    // The first child runs a command and asks for another each time one
    // ends, so it is live until it is cancelled, however slow the machine.
    // The session stays in `allow` through the options install: in
    // `regular` the command waited on an approval nobody could give, and
    // the child stopped, freeing its slot, as soon as it asked.
    let command = unique_sleep();
    let (provider, _) = per_agent(move |who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-a",
            "spawn",
            json!({ "agent": "scout", "task": "a", "background": true }),
        )]),
        ("lead", 1) => tool_calls(&[(
            "call-b",
            "spawn",
            json!({ "agent": "scout", "task": "b", "background": true }),
        )]),
        ("lead", 2) => tool_calls(&[("call-cancel", "spawn_cancel", json!({ "ids": ["a"] }))]),
        ("scout", _) => tool_calls(&[("call-sleep", "shell", json!({ "command": command }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    super::session_options::install(&s, "rb.opt.spawn = { max_live = 1 }").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-a").await;
    assert!(!is_error, "{output}");
    assert!(output.contains(r#""status":"running""#), "{output}");
    let (refused, is_error) = s.result_of("call-b").await;
    assert!(is_error, "{refused}");
    assert!(
        refused.contains("too many live child agents")
            && refused.contains("1 child of this session's tree is still running")
            && refused.contains("rb.opt.spawn.max_live limit of 1"),
        "{refused}"
    );
    // The run that holds the slot is cancelled, so the test leaves nothing
    // running.
    let (cancelled, is_error) = s.result_of("call-cancel").await;
    assert!(!is_error, "{cancelled}");
    assert!(cancelled.contains("cancelled"), "{cancelled}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhausting_one_child_leaves_a_fresh_budget_for_the_next() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "first",
            "spawn",
            json!({"agent":"scout", "background":false, "task":"loop"}),
        )]),
        ("lead", 1) => tool_calls(&[(
            "second",
            "spawn",
            json!({"agent":"scout", "background":false, "task":"finish"}),
        )]),
        ("scout", 0) => tool_calls(&[("read", "read_file", json!({"path":"missing"}))]),
        ("scout", _) => text("fresh budget"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    super::session_options::install(&s, "rb.opt.spawn = { max_turns = 1 }").await;
    define(&s, agent("scout", &["read_file"], SpawnAllowList::None, 0)).await;
    daemon_turn(&s, "go").await;
    let (first, failed) = s.result_of("first").await;
    assert!(failed && first.contains("max_turns reached (1)"), "{first}");
    assert_eq!(
        answer(s.result_of("second").await),
        ("fresh budget".into(), false)
    );
    assert_eq!(requests_of(&requests, "scout").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_limit_notice_tells_the_parent_how_to_recover() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "background",
            "spawn",
            json!({"agent":"scout", "background":true, "task":"inspect"}),
        )]),
        ("scout", _) => tool_calls(&[("read", "read_file", json!({"path":"missing"}))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    super::session_options::install(&s, "rb.opt.spawn = { max_turns = 1 }").await;
    define(&s, agent("scout", &["read_file"], SpawnAllowList::None, 0)).await;
    daemon_turn(&s, "go").await;
    // The notice may join a busy parent or wake it after its turn ends.
    let notices = || {
        requests_of(&requests, "lead")
            .iter()
            .flat_map(notices_in)
            .collect::<Vec<_>>()
    };
    // Let the wake finish its hooks before the test drops its workspace.
    until("the parent to finish handling the limit notice", || {
        !notices().is_empty() && !s.app.turn_running(&s.id)
    })
    .await;
    let notice = &notices()[0];
    for expected in [
        r#"status="failed""#,
        "max_turns reached (1)",
        "agent_transcript",
        "spawn_id",
        "new child",
    ] {
        assert!(notice.contains(expected), "{notice}");
    }
    assert_eq!(requests_of(&requests, "scout").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_reads_the_completed_tool_batch_after_a_turn_limit_and_resumes() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "first",
            "spawn",
            json!({"agent":"scout","background":false,"task":"check both files"}),
        )]),
        ("scout", 0) => tool_calls(&[
            ("left", "read_file", json!({"path":"left.txt"})),
            ("right", "read_file", json!({"path":"missing.txt"})),
        ]),
        ("lead", 1) => {
            let (output, failed) = result_in(request, "first").unwrap();
            assert!(
                failed
                    && output.contains("max_turns reached (1)")
                    && output.contains("agent_transcript"),
                "{output}"
            );
            let first: serde_json::Value = serde_json::from_str(&output).unwrap();
            tool_calls(&[(
                "page",
                "agent_transcript",
                json!({"spawn_id":first["alias"],"limit":2}),
            )])
        }
        ("lead", 2) => {
            let (output, failed) = result_in(request, "page").unwrap();
            assert!(
                !failed && output.contains("actual file contents") && output.contains("right"),
                "{output}"
            );
            let page: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert!(page["next_before"].is_string());
            tool_calls(&[
                (
                    "older",
                    "agent_transcript",
                    json!({"spawn_id":page["spawn_id"],"before":page["next_before"]}),
                ),
                (
                    "self",
                    "agent_transcript",
                    json!({"spawn_id":request.session_id}),
                ),
            ])
        }
        ("lead", 3) => tool_calls(&[(
            "again",
            "spawn",
            json!({"resume":spawn_ids_in(request)[0],"background":false,"task":"report your findings"}),
        )]),
        ("scout", 1) => text("resumed with context"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    super::session_options::install(&s, "rb.opt.spawn = { max_turns = 1 }").await;
    std::fs::write(s.work.join("left.txt"), "actual file contents").unwrap();
    define(&s, agent("scout", &["read_file"], SpawnAllowList::None, 0)).await;
    daemon_turn(&s, "go").await;
    let (older, failed) = s.result_of("older").await;
    assert!(!failed && older.contains("check both files"), "{older}");
    assert!(s.result_of("self").await.1);
    assert_eq!(
        answer(s.result_of("again").await),
        ("resumed with context".into(), false)
    );
    assert_eq!(requests_of(&requests, "scout").len(), 2);
}

/// An agent can set a tighter cap than the default for each run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_own_max_turns_caps_its_run() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "capped", "background": false, "task": "count" }),
        )]),
        // Each answer asks for a file the run never has, so it keeps making
        // requests until its own cap stops it.
        ("capped", _) => {
            tool_calls(&[("call-read", "read_file", json!({ "path": "no-such-file" }))])
        }
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut capped = agent("capped", &["read_file"], SpawnAllowList::None, 0);
    capped.limits.max_turns = Some(2);
    define(&s, capped).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    assert!(output.contains("max_turns reached (2)"), "{output}");
    assert_eq!(
        requests_of(&requests, "capped").len(),
        2,
        "the third request was refused before the provider saw it"
    );
}

/// The one result payload: a foreground spawn answers the run's id, alias and
/// end, and the child's output, and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreground_spawn_answers_the_one_result_payload() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser" }),
        )]),
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    let mut keys: Vec<&str> = payload
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "agent",
            "alias",
            "elapsed_seconds",
            "is_error",
            "output",
            "spawn_id",
            "status"
        ],
        "{output}"
    );
    assert_eq!(payload["agent"], "scout", "{output}");
    assert_eq!(payload["alias"], "map-the-parser", "{output}");
    assert_eq!(payload["status"], "completed", "{output}");
    assert_eq!(payload["is_error"], false, "{output}");
    assert_eq!(payload["output"], "scouted", "{output}");
    assert_eq!(payload["elapsed_seconds"], 0, "{output}");
    // The id is the child's session, which the roster answers by that name.
    let id = payload["spawn_id"].as_str().unwrap().to_string();
    let roster = s.app.spawns.roster_of(&s.id);
    assert_eq!(
        roster.iter().find(|row| row.run_id == id).unwrap().alias,
        "map-the-parser"
    );
}

/// A viewer never changes the input owner's default. An explicit flag
/// overrides either default.
#[tokio::test]
async fn spawn_uses_the_input_owners_default_unless_overridden() {
    use rb_ipc::ClientKind::{Headless, Tui};
    for (owner, viewer, flag, expected) in [
        (Headless, Tui, None, "completed"),
        (Tui, Headless, None, "running"),
        (Headless, Tui, Some(true), "running"),
        (Tui, Headless, Some(false), "completed"),
    ] {
        let mut input = json!({"agent":"worker", "task":"inspect"});
        if let Some(background) = flag {
            input["background"] = json!(background);
        }
        let (provider, _) = per_agent(move |who, n, _| match (who, n) {
            ("lead", 0) => tool_calls(&[("launch", "spawn", input.clone())]),
            _ => text("done"),
        });
        let s = test_session(fake_config(), provider, "regular", "").await;
        define(&s, agent("worker", &[], SpawnAllowList::None, 0)).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(
            s.app
                .attach_as(&s.id, tx.clone(), owner)
                .await
                .unwrap()
                .is_input_owner
        );
        assert!(
            !s.app
                .attach_as(&s.id, tx, viewer)
                .await
                .unwrap()
                .is_input_owner
        );

        daemon_turn(&s, "delegate").await;
        let (output, error) = s.result_of("launch").await;
        assert!(!error, "{output}");
        let payload: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(payload["status"], expected, "{owner:?} {flag:?}");
    }
}

/// Only a top-level session may start a background child: a child passing
/// `background: true` is refused, and nothing runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_cannot_start_a_background_child() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-planner",
            "spawn",
            json!({ "agent": "planner", "background": false, "task": "plan" }),
        )]),
        ("planner", 0) => tool_calls(&[(
            "call-bg",
            "spawn",
            json!({ "agent": "explore", "task": "look", "background": true }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, spawner("planner", &[], &["explore"])).await;
    define(&s, agent("explore", &[], SpawnAllowList::None, 0)).await;

    s.send("go", CancellationToken::new()).await;

    assert!(
        requests_of(&requests, "explore").is_empty(),
        "no grandchild may run in the background"
    );
    let planner = requests_of(&requests, "planner");
    let (output, is_error) = result_in(&planner[1], "call-bg").expect("answered");
    assert!(is_error, "{output}");
    assert!(
        output.contains("only the top-level session may start a background child"),
        "{output}"
    );
}

/// Every id `wait` takes is the caller's own child's id or alias: the
/// caller's own alias reaches its own child, another session's alias of the
/// same shape is refused by name, and so is a stranger. A zero timeout
/// answers at once, running child and all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_resolves_aliases_among_the_callers_own_children() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "call-own",
                "spawn",
                json!({ "agent": "scout", "task": "map the parser", "background": true }),
            ),
            (
                "call-check",
                "wait",
                json!({ "ids": ["map-the-parser"], "timeout_ms": 0 }),
            ),
            (
                "call-foreign",
                "wait",
                json!({ "ids": ["map-elsewhere"], "timeout_ms": 0 }),
            ),
            (
                "call-stranger",
                "wait",
                json!({ "ids": ["ghost"], "timeout_ms": 0 }),
            ),
        ]),
        ("scout", 0) => tool_calls(&[("slow", "shell", json!({ "command": "sleep 1" }))]),
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;
    // Another session's run in the same service, which `s` must not reach.
    s.app.spawns.register(
        "other-run",
        "other-parent",
        "other-parent",
        "explore",
        "map elsewhere",
        true,
        CancellationToken::new(),
        Default::default(),
    );

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-own").await;
    assert!(!is_error, "{output}");
    let launched: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(launched["alias"], "map-the-parser", "{output}");
    // The caller's own alias answers its own child, whatever it reached by
    // then, never the other parent's run. The zero timeout looked once.
    let (output, is_error) = s.result_of("call-check").await;
    assert!(!is_error, "{output}");
    let checked: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(checked["reason"], "timeout", "{output}");
    let runs = checked["spawns"].as_array().expect("spawns");
    assert_eq!(runs.len(), 1, "{output}");
    assert_eq!(runs[0]["spawn_id"], launched["spawn_id"], "{output}");
    assert_eq!(runs[0]["status"], "running", "{output}");
    assert_eq!(checked["still_running"], 1, "{output}");
    // Another session's alias, and a name nobody has, are refused by name.
    let (output, is_error) = s.result_of("call-foreign").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("spawn \"map-elsewhere\" is another session's child"),
        "{output}"
    );
    let (output, is_error) = s.result_of("call-stranger").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("unknown spawn_id or alias: ghost"),
        "{output}"
    );
    assert!(s.app.spawns.view("other-run").is_some(), "untouched");
}

/// Several spawn calls in one reply run at the same time: `spawn` is a
/// shared tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_calls_in_one_reply_run_together() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let active = Arc::new(AtomicU32::new(0));
    let most = Arc::new(AtomicU32::new(0));
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            (
                "call-0",
                "spawn",
                json!({ "agent": "a", "background": false, "task": "0" }),
            ),
            (
                "call-1",
                "spawn",
                json!({ "agent": "a", "background": false, "task": "1" }),
            ),
            (
                "call-2",
                "spawn",
                json!({ "agent": "a", "background": false, "task": "2" }),
            ),
        ]),
        _ => text("done"),
    });
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    app.set_provider_for_test(provider).await;
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = session.id.clone();
    let handle = Arc::new(Mutex::new(session));
    install_test_runtime(&app, &id).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    let tools = {
        let (active, most) = (active.clone(), most.clone());
        tools_with_fake_spawn(&app, move |_| {
            let (active, most) = (active.clone(), most.clone());
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                rb_tools::ToolOutput::ok("ok")
            }
        })
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    run_turn_with_options(
        &test_turn_setup(
            app.providers.default_slot().await.provider,
            tools,
            scratch_dir(),
            "claude-sonnet-4-5".into(),
            runtime.engine.clone(),
            "regular".into(),
        ),
        &mut *handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options");
    assert_eq!(most.load(Ordering::SeqCst), 3, "all three ran at once");
}

/// What a lead and a child are told about the agents they may start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_tool_descriptions_list_registered_agents() {
    let dir = TestDir::new();
    let init = dir.join("init.lua");
    std::fs::write(
        &init,
        r#"
        rb.agents.register("docs_bot", {
          label = "Docs Bot",
          description = "Keeps the user guide\n  in sync with the code.",
          prompt = "You update docs.",
          tools = { "read_file" },
          spawn = { allow = {}, max_depth = 0 },
        })
        "#,
    )
    .expect("write init.lua");
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let runtime = SessionRuntime::new(&init, None).expect("SessionRuntime::new");
    let modes = crate::spawn::mode_leniencies(&runtime.engine);
    let description = |context: &rb_agent::agents::SpawnContext, name: &str| {
        app.session_tools(context, &runtime.host, true, &app.tools())
            .get(name)
            .map(|tool| tool.descriptor().description.clone())
    };

    let lead =
        rb_agent::agents::SpawnContext::top_level("s", ("p", "m"), "regular", modes.clone(), 3);
    let spawn = description(&lead, "spawn").expect("the lead may spawn");
    assert!(spawn.contains("Available agents:"), "{spawn}");
    assert!(spawn.contains("Omit agent for general work"), "{spawn}");
    assert!(
        spawn.contains("Tools: all child tools including use_skill"),
        "{spawn}"
    );
    assert!(
        spawn.contains("in sync with the code. Tools: read_file."),
        "{spawn}"
    );
    assert!(spawn.contains("\n- explore: Locate code"), "{spawn}");
    assert!(
        spawn.contains("\n- executor: General implementation"),
        "{spawn}"
    );
    // A user-defined agent appears, its description on one line.
    assert!(
        spawn.contains("\n- docs_bot: Keeps the user guide in sync with the code."),
        "{spawn}"
    );
    // Only the lead's spawn says it may run in the background.
    assert!(spawn.contains("background by default"), "{spawn}");
    assert!(spawn.contains("search list_models"), "{spawn}");
    let tools = app.session_tools(&lead, &runtime.host, true, &app.tools());
    let background =
        &tools.get("spawn").unwrap().descriptor().input_schema["properties"]["background"];
    assert!(
        background.get("default").is_none(),
        "the owner determines the default"
    );
    assert!(
        background["description"]
            .as_str()
            .unwrap()
            .contains("false in headless runs")
    );
    for tool in [
        "spawn_cancel",
        "wait",
        "monitor_register",
        "agent_transcript",
    ] {
        assert!(description(&lead, tool).is_some(), "{tool}");
    }
    assert!(
        description(&lead, "spawn_async").is_none(),
        "spawn_async is gone"
    );

    // A child that may only spawn `explore` is told about `explore` alone, and
    // nothing of the background: no `background` input and no children of
    // its own to stop, though it may still `wait` on what is addressed to
    // it.
    let planner = {
        let agents = runtime.host.agents_registry();
        let locked = agents.lock().unwrap();
        locked.get_agent("planner").cloned().expect("planner")
    };
    let child = rb_agent::agents::SpawnContext {
        depth: 1,
        remaining_depth: 1,
        agent: Some(planner),
        ..lead.clone()
    };
    let child_tools = app.session_tools(&child, &runtime.host, false, &app.tools());
    let spawn = child_tools
        .get("spawn")
        .map(|tool| tool.descriptor().description.clone())
        .expect("the planner may spawn");
    assert!(spawn.contains("\n- explore: "), "{spawn}");
    assert!(!spawn.contains("- docs_bot"), "{spawn}");
    assert!(!spawn.contains("- executor"), "{spawn}");
    assert!(!spawn.contains("background"), "{spawn}");
    assert!(
        child_tools
            .get("spawn")
            .and_then(|tool| tool.descriptor().input_schema.get("properties"))
            .and_then(|props| props.get("background"))
            .is_none(),
        "the child's schema has no background input"
    );
    assert!(
        child_tools.get("spawn_cancel").is_none(),
        "a child stops nothing"
    );
    assert!(child_tools.get("wait").is_some(), "a child may wait");

    // With no depth left, no spawn tool at all.
    let spent = rb_agent::agents::SpawnContext {
        remaining_depth: 0,
        ..lead
    };
    assert!(description(&spent, "spawn").is_none());
    assert!(description(&spent, "spawn_async").is_none());
}

/// A backend that records the plans it is handed and answers without
/// running anything.
#[derive(Default)]
struct RecordingBackend {
    plans: std::sync::Mutex<Vec<rb_agent::agents::ChildPlan>>,
}

struct Answered(String);

#[async_trait::async_trait]
impl crate::ChildRun for Answered {
    async fn wait(self: Box<Self>) -> crate::ChildOutcome {
        crate::ChildOutcome {
            status: AgentNoticeStatus::Completed,
            output: self.0,
            usage: Default::default(),
            result: None,
        }
    }
}

#[async_trait::async_trait]
impl crate::SpawnBackend for RecordingBackend {
    fn name(&self) -> &str {
        "recording"
    }

    async fn start(
        &self,
        plan: rb_agent::agents::ChildPlan,
        _claim: rb_script::spawn::SpawnClaim,
        _cancel: CancellationToken,
    ) -> Result<Box<dyn crate::ChildRun>> {
        let answer = format!("remote: {}", plan.task);
        self.plans.lock().unwrap().push(plan);
        Ok(Box::new(Answered(answer)))
    }
}

/// A host's backend runs the child the engine decided: it gets the plan,
/// with the parent's tool call the child runs under, after `agent.spawn`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_backend_runs_the_planned_child() {
    let backend = Arc::new(RecordingBackend::default());
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "explore", "background": false, "task": "map it", "mode": "dangerous", "model": "Luna" }),
        )]),
        _ => text("done"),
    });
    let session = crate::testing::test_session_on(
        fake_config(),
        |config| {
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(crate::testing::bundled_plugins())
                .spawn_backend(backend.clone())
                .build()
        },
        provider,
        "dangerous",
        "rb.providers.register('anthropic')",
    )
    .await;
    session
        .app
        .get_runtime(&session.id)
        .await
        .unwrap()
        .set_mode("regular".into())
        .await;
    session
        .app
        .providers
        .record_model_listing(
            "anthropic",
            false,
            rb_providers::ModelListing::Listed(rb_providers::ModelList {
                slugs: vec!["claude-sonnet-4-5".into(), "lab/luna-2".into()],
                ..Default::default()
            }),
        )
        .await;
    session
        .send("start a Luna agent", CancellationToken::new())
        .await;
    assert_eq!(
        answer(session.result_of("call-spawn").await),
        ("remote: map it".to_string(), false)
    );
    let plans = backend.plans.lock().unwrap().clone();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.parent_tool_use_id.as_deref(), Some("call-spawn"));
    assert_eq!(plan.agent.name, "explore");
    assert_eq!(plan.provider, "anthropic");
    assert_eq!(plan.model, "lab/luna-2");
    assert_eq!(
        plan.mode, "regular",
        "explore inherits regular despite a request for dangerous"
    );
    assert_eq!(plan.lineage.depth, 1);
    assert_eq!(plan.lineage.parent_session_id, session.id);
}

/// A child that needs an approval nobody can give used to end as if it had
/// finished, with whatever text it had written. The parent must be told why
/// it stopped and which tool it wanted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_stopped_by_an_approval_says_so_and_names_the_tool() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "worker", "background": false, "task": "run it", "mode": "regular" }),
        )]),
        ("worker", 0) => tool_calls(&[("child-shell", "shell", json!({ "command": "make" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("worker", &["shell"], SpawnAllowList::None, 0)).await;

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("a tool call needed an approval that nobody could give (shell)"),
        "{output}"
    );
}

// ---------------------------------------------------------------------------
// Schema-validated results: `output_schema` and `submit_result`
// ---------------------------------------------------------------------------

/// The schema the spawn tests ask for: a summary plus findings with a path
/// and text, in the checker's supported subset.
fn findings_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "summary": { "type": "string" },
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "severity": { "type": "string", "enum": ["info", "warn", "error"] },
                        "text": { "type": "string" }
                    },
                    "required": ["path", "text"]
                }
            }
        },
        "required": ["summary", "findings"]
    })
}

/// A valid answer to [`findings_schema`].
fn findings_result() -> serde_json::Value {
    json!({
        "summary": "clean",
        "findings": [
            { "path": "src/lib.rs", "line": 3, "severity": "warn", "text": "unused import" }
        ]
    })
}

/// A child spawned with a schema records its result through `submit_result`,
/// the turn ends with that batch of results, and the parent's payload carries
/// the recorded object as `result`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_child_records_its_result_and_the_turn_ends_with_the_batch() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map it", "output_schema": findings_schema() }),
        )]),
        ("scout", 0) => tool_calls(&[("child-submit", "submit_result", findings_result())]),
        _ => text("the turn should have ended"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(payload["status"], "completed", "{output}");
    assert_eq!(payload["is_error"], false, "{output}");
    assert_eq!(payload["result"], findings_result(), "{output}");
    // The submit ended the turn: no request follows the batch it belongs to.
    assert_eq!(
        requests_of(&requests, "scout").len(),
        1,
        "submit_result ends the child's turn after its batch"
    );
    // The child answered `{"recorded": true}`, not its prose.
    let child_id = payload["spawn_id"].as_str().unwrap().to_string();
    let child = s.app.store().load(&child_id).await.expect("child record");
    assert_eq!(
        crate::testing::results_in(&child.messages, "child-submit"),
        vec![("{\"recorded\": true}".to_string(), false)]
    );
}

/// A submit the schema refuses is a tool error naming the path, and the model
/// retries in the same turn: the retry records the result and ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invalid_submit_result_names_the_path_and_a_retry_records_it() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map it", "output_schema": findings_schema() }),
        )]),
        ("scout", 0) => tool_calls(&[(
            "submit-bad",
            "submit_result",
            json!({
                "summary": "half done",
                "findings": [{ "path": 7, "text": "not a path" }]
            }),
        )]),

        ("scout", 1) => tool_calls(&[("submit-good", "submit_result", findings_result())]),
        _ => text("the turn should have ended"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let scout = requests_of(&requests, "scout");
    assert_eq!(
        scout.len(),
        2,
        "the model retries the submit in the same run"
    );
    let (error, is_error) = result_in(&scout[1], "submit-bad").expect("carried the first result");
    assert!(is_error, "{error}");
    assert!(
        error.contains("submit_result") && error.contains("input.findings[0].path"),
        "{error}"
    );
    assert!(error.contains("expected string"), "{error}");
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(payload["status"], "completed", "{output}");
    assert_eq!(payload["result"], findings_result(), "{output}");
}

/// A schema child that ends its turn without recording one is nudged exactly
/// once. A turn that still ends without a result fails the run and keeps the
/// prose as the output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_child_that_never_submits_is_nudged_once_then_fails() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map it", "output_schema": findings_schema() }),
        )]),
        ("scout", _) => text("nothing to report"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let scout = requests_of(&requests, "scout");
    assert_eq!(scout.len(), 2, "exactly one nudge, then the run ends");
    let nudged = scout[1].messages.iter().any(|m| {
        m.content.iter().any(|block| match block {
            ContentBlock::Text { text } => text.contains("submit_result"),
            _ => false,
        })
    });
    assert!(nudged, "the follow-up asks the child to call submit_result");
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(payload["status"], "failed", "{output}");
    assert_eq!(payload["is_error"], true, "{output}");
    assert_eq!(payload["output"], "nothing to report", "{output}");
    assert!(
        payload.get("result").is_none(),
        "no result without a submit: {output}"
    );
}

/// A schema outside the checker's subset refuses the spawn, with the
/// keyword's path in the message, and no child runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_the_checker_refuses_refuses_the_spawn() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "scout",
                "task": "map it",
                "output_schema": { "type": "object", "anyOf": [] }
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    assert!(output.contains("output_schema refused"), "{output}");
    assert!(output.contains("input_schema"), "{output}");
    assert!(output.contains("anyOf"), "{output}");
    assert!(
        requests_of(&requests, "scout").is_empty(),
        "a refused spawn starts no child"
    );
}

/// Over the 8 KiB cap, the schema is refused with the cap named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_over_the_cap_refuses_the_spawn() {
    let (provider, _) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => {
            let mut schema = findings_schema();
            schema["properties"]["pad"] = json!({
                "type": "string",
                "description": "x".repeat(9 * 1024)
            });
            tool_calls(&[(
                "call-spawn",
                "spawn",
                json!({ "agent": "scout", "task": "map it", "output_schema": schema }),
            )])
        }
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("output_schema refused") && output.contains("the cap is 8192"),
        "{output}"
    );
}

/// Two submits in one batch: the first records, the second answers `already
/// recorded`, and the turn still ends with the batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_submit_result_in_one_batch_is_already_recorded() {
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map it", "output_schema": findings_schema() }),
        )]),
        ("scout", 0) => tool_calls(&[
            ("submit-a", "submit_result", findings_result()),
            (
                "submit-b",
                "submit_result",
                json!({ "summary": "again", "findings": [] }),
            ),
        ]),
        _ => text("the turn should have ended"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;

    assert_eq!(
        requests_of(&requests, "scout").len(),
        1,
        "the turn ends with the batch, first submit included"
    );
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let payload: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(payload["status"], "completed", "{output}");
    assert_eq!(payload["result"], findings_result(), "{output}");
    let child_id = payload["spawn_id"].as_str().unwrap().to_string();
    let child = s.app.store().load(&child_id).await.expect("child record");
    assert_eq!(
        crate::testing::results_in(&child.messages, "submit-a"),
        vec![("{\"recorded\": true}".to_string(), false)]
    );
    let (second, is_error) = crate::testing::results_in(&child.messages, "submit-b")
        .into_iter()
        .next()
        .expect("the second submit has a result");
    assert!(is_error, "{second}");
    assert!(second.contains("already recorded"), "{second}");
}

// ---------------------------------------------------------------------------
// Fork children: a child that inherits the parent's context
// ---------------------------------------------------------------------------

/// The JSON of a request's tool descriptors, for equality checks.
fn json_of<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).expect("serialize")
}

/// The debug rendering of a request's parts, for equality checks of the
/// types that do not serialize.
fn debug_of<T: std::fmt::Debug>(value: &T) -> String {
    format!("{value:?}")
}

/// [`debug_of`] for a slice.
fn debug_of_slice<T: std::fmt::Debug>(value: &[T]) -> String {
    format!("{value:?}")
}

/// The child requests a spawn made: the ones whose session is not the
/// parent's, in order.
fn child_requests(
    requests: &Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    parent_id: &str,
) -> Vec<ProviderRequest> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.session_id.as_deref() != Some(parent_id))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forks_first_request_continues_the_parents_last_one() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => text("first answer"),
        // The fork runs while the read waits; it is request 2.
        1 => tool_calls(&[
            (
                "call-fork",
                "spawn",
                json!({ "agent": "fork", "background": false, "task": "the side task" }),
            ),
            ("call-read", "read_file", json!({ "path": "notes.txt" })),
        ]),
        2 => text("fork answer"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    std::fs::write(s.work.join("notes.txt"), "a note\n").expect("write note");

    s.handle.lock().await.reasoning_effort = Some(rb_schema::model::ReasoningEffort::High);
    s.send("warm up", CancellationToken::new()).await;
    s.send("what is in the notes file?", CancellationToken::new())
        .await;

    let all = requests.lock().unwrap().clone();
    assert!(all.len() >= 4, "two parent turns, the fork, one more");
    let (parent_last, fork_first) = (&all[1], &all[2]);
    assert_eq!(
        fork_first.session_id.as_deref(),
        Some(
            child_requests(&requests, &s.id)[0]
                .session_id
                .as_deref()
                .unwrap()
        ),
        "the request list and the child agree on which is the fork"
    );
    // The system blocks and the tool descriptors replay the parent's byte
    // for byte, so the provider's cache prefix holds.
    assert_eq!(debug_of(&fork_first.system), debug_of(&parent_last.system));
    assert_eq!(json_of(&fork_first.tools), json_of(&parent_last.tools));
    assert_eq!(fork_first.model, parent_last.model);
    assert_eq!(fork_first.reasoning_effort, parent_last.reasoning_effort);
    assert_eq!(fork_first.max_tokens, parent_last.max_tokens);
    assert_eq!(fork_first.temperature, parent_last.temperature);
    // The messages are the parent's, then the assistant message that holds
    // the spawn call, then the directive that answers both of its calls.
    assert_eq!(
        debug_of_slice(&fork_first.messages[..parent_last.messages.len()]),
        debug_of_slice(&parent_last.messages),
        "the inherited prefix equals the parent's last request"
    );
    assert_eq!(fork_first.messages.len(), parent_last.messages.len() + 2);
    let directive = &fork_first.messages[fork_first.messages.len() - 1];
    let outputs: Vec<(String, bool)> = directive
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error,
                ..
            } => Some((tool_use_id.clone(), output.clone())).map(|(id, out)| {
                let _ = is_error;
                (format!("{id}: {out}"), false)
            }),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2, "every call of the message is answered");
    let flat = outputs
        .iter()
        .map(|(line, _)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(flat.contains("call-fork"), "{flat}");
    assert!(flat.contains("Your task: the side task"), "{flat}");
    assert!(flat.contains("call-read"), "{flat}");
    assert!(flat.contains("Not run in this fork."), "{flat}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_forks_of_one_message_each_answer_every_call() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            (
                "fork-a",
                "spawn",
                json!({ "agent": "fork", "background": false, "task": "alpha side" }),
            ),
            (
                "fork-b",
                "spawn",
                json!({ "agent": "fork", "background": false, "task": "beta side" }),
            ),
            (
                "fork-c",
                "spawn",
                json!({ "agent": "fork", "background": false, "task": "gamma side" }),
            ),
        ]),
        1..=3 => text("fork answer"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    s.send("go", CancellationToken::new()).await;

    let children = child_requests(&requests, &s.id);
    assert_eq!(children.len(), 3, "one request per fork");
    for child in &children {
        let directive = child.messages.last().expect("the directive");
        let blocks: Vec<&ContentBlock> = directive
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
            .collect();
        assert_eq!(blocks.len(), 3, "each fork answers all three calls");
        let own = blocks
            .iter()
            .filter(|block| {
                matches!(block, ContentBlock::ToolResult { output, .. }
                    if output.contains("Your task:"))
            })
            .count();
        assert_eq!(own, 1, "exactly one call is this fork's own");
        let others = blocks
            .iter()
            .filter(|block| {
                matches!(block, ContentBlock::ToolResult { output, .. }
                    if output == "Started in another fork.")
            })
            .count();
        assert_eq!(others, 2, "the other two went to other forks");
    }
    // Each fork continues the whole prefix, including the other calls of
    // the same message. The forks run in parallel, so their requests may
    // arrive in any order: each task is some fork's own.
    for task in ["alpha side", "beta side", "gamma side"] {
        let own = children.iter().filter(|child| {
            child
                .messages
                .last()
                .expect("the directive")
                .content
                .iter()
                .any(|block| {
                    matches!(block,
                    ContentBlock::ToolResult { output, .. } if output.contains(task))
                })
        });
        assert_eq!(own.count(), 1, "{task} is exactly one fork's own task");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_cannot_wait_or_spawn_in_the_background() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-fork",
            "spawn",
            json!({ "agent": "fork", "background": false, "task": "the side task" }),
        )]),
        // The fork tries both calls its parent's list offers that a fork
        // may not use. Both stay in the list (removing them would change
        // it) and fail here.
        1 => tool_calls(&[
            ("call-wait", "wait", json!({})),
            (
                "call-bg",
                "spawn",
                json!({ "agent": "fork", "task": "another", "background": true }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    s.send("go", CancellationToken::new()).await;

    let children = child_requests(&requests, &s.id);
    assert_eq!(children.len(), 2, "the fork went on after the refusals");
    let fork_second = &children[1];
    let (wait, wait_error) = result_in(fork_second, "call-wait").expect("wait answered");
    assert!(wait_error, "{wait}");
    assert!(wait.contains("wait is not available in a fork"), "{wait}");
    let (spawn, spawn_error) = result_in(fork_second, "call-bg").expect("spawn answered");
    assert!(spawn_error, "{spawn}");
    assert!(
        spawn.contains("spawn with background is not available in a fork"),
        "{spawn}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_of_a_fork_is_refused_at_call_time() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-fork",
            "spawn",
            json!({ "agent": "brancher", "background": false, "task": "the side task" }),
        )]),
        1 => tool_calls(&[(
            "call-nested",
            "spawn",
            json!({ "agent": "fork", "task": "a fork of a fork" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    // A fork that may start agents, so the nested call reaches the
    // fork-of-fork rule and not the allowlist or the depth limit.
    let mut branching = agent("brancher", &[], SpawnAllowList::All, 2);
    branching.context = AgentContext::Fork;
    define(&s, branching).await;

    s.send("go", CancellationToken::new()).await;

    let children = child_requests(&requests, &s.id);
    assert_eq!(children.len(), 2, "the fork went on after the refusal");
    let (output, is_error) = result_in(&children[1], "call-nested").expect("answered");
    assert!(is_error, "{output}");
    assert!(
        output.contains("may not start another") && output.contains("Do not retry"),
        "{output}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_with_a_provider_model_or_effort_override_is_refused() {
    for (field, value) in [
        ("provider", "zai"),
        ("model", "claude-haiku-4-5-20251001"),
        ("effort", "off"),
    ] {
        let mut input = json!({ "agent": "fork", "task": "side" });
        input[field] = json!(value);
        let (provider, requests) = FnProvider::new(move |call, _| match call {
            0 => tool_calls(&[("call-fork", "spawn", input.clone())]),
            _ => text("done"),
        });
        let s = test_session(fake_config(), provider, "dangerous", "").await;
        s.send("go", CancellationToken::new()).await;
        assert!(
            child_requests(&requests, &s.id).is_empty(),
            "no child ran for an overridden {field}"
        );
        let parent_requests = requests.lock().unwrap();
        let (output, is_error) = result_in(&parent_requests[1], "call-fork").expect("answered");
        assert!(is_error, "{field}: {output}");
        assert!(
            output.contains("a fork runs on its parent's provider and model"),
            "{field}: {output}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_over_the_context_limit_is_refused() {
    // A window the catalog knows, so the limit has something to cut at.
    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).expect("scratch");
    std::fs::write(
        dir.join("init.lua"),
        r#"
rb.providers.register("anthropic", {
  models = { ["claude-sonnet-4-5"] = { context_window = 200000 } },
})
"#,
    )
    .expect("write init");
    let config = crate::testing::fake_config_in(&dir, &[]);

    for (tokens, refused) in [(150_000u32, true), (50_000, false)] {
        let app = Arc::new(build_engine(config.clone()).expect("build_engine"));
        install_echo_provider(&app).await;
        let mut parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        let parent_id = parent.id.clone();
        parent.messages = vec![
            TranscriptMessage::user_text("hello"),
            TranscriptMessage::assistant_text("hi"),
        ];
        parent.last_context_tokens = tokens;
        app.store().save(&parent).await.expect("save parent");
        app.insert_session_for_test(parent).await;
        install_test_runtime(&app, &parent_id).await;
        app.sessions
            .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
            .await;

        let req = rb_agent::agents::SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "fork".into(),
            task: "side task".into(),
            cwd: scratch_dir(),
            title: None,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        };
        if refused {
            let err = app
                .clone()
                .spawn_child(req)
                .await
                .expect_err("over the limit");
            assert!(
                format!("{err:#}").contains("fork refused")
                    && format!("{err:#}").contains("fork_max_context"),
                "{err:#}"
            );
        } else {
            let result = app.clone().spawn_child(req).await.expect("under the limit");
            assert!(!result.is_error, "the fork ran: {}", result.output);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_with_an_output_schema_gets_submit_result_after_the_parents_tools() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-fork",
            "spawn",
            json!({
                "agent": "fork",
                "background": false, "task": "the side task",
                "output_schema": {
                    "type": "object",
                    "properties": { "summary": { "type": "string" } },
                    "required": ["summary"],
                    "additionalProperties": false,
                },
            }),
        )]),
        // The fork records its result and ends.
        1 => tool_calls(&[(
            "fork-submit",
            "submit_result",
            json!({ "summary": "all good" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    s.send("go", CancellationToken::new()).await;

    let all = requests.lock().unwrap().clone();
    let children = child_requests(&requests, &s.id);
    assert_eq!(children.len(), 1, "the fork made one request");
    let fork = &children[0];
    let parent_last = &all[0];
    // The set is sorted by name, so the property is the parent's list
    // plus `submit_result` and nothing else: every other descriptor is
    // byte-identical.
    let mut names: Vec<String> = fork.tools.iter().map(|tool| tool.name.clone()).collect();
    names.remove(
        names
            .iter()
            .position(|n| n == "submit_result")
            .expect("offered"),
    );
    assert_eq!(
        names,
        parent_last
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(fork.tools.len(), parent_last.tools.len() + 1);
    let fork_without_submit: Vec<_> = fork
        .tools
        .iter()
        .filter(|tool| tool.name != "submit_result")
        .cloned()
        .collect();
    assert_eq!(
        json_of(&fork_without_submit),
        json_of(&parent_last.tools),
        "the tool list is the parent's plus submit_result"
    );
    assert_eq!(debug_of(&fork.system), debug_of(&parent_last.system));
}

// ---------------------------------------------------------------------------
// Resuming a finished child
// ---------------------------------------------------------------------------

/// Every text block of a record's transcript, in order.
fn transcript_texts(record: &SessionRecord) -> Vec<String> {
    record
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The first saved child `app`'s parent spawned, as a persisted record.
async fn saved_child(app: &Arc<Engine>, parent_id: &str) -> SessionRecord {
    let children: Vec<_> = app
        .store()
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.parent_id.as_deref() == Some(parent_id))
        .collect();
    assert_eq!(children.len(), 1, "one child of the parent on disk");
    app.store().load(&children[0].id).await.unwrap()
}

/// A parent session with a runtime, a bus and the agent `agent` registered,
/// ready to spawn or resume.
async fn parent_ready_to_spawn(app: &Arc<Engine>, agent: &str) -> String {
    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = parent.id.clone();
    app.insert_session_for_test(parent).await;
    install_test_runtime(app, &id).await;
    register_test_agent(app, &id, agent).await;
    app.sessions
        .insert_bus(id.clone(), Arc::new(SessionBus::new(&id)))
        .await;
    id
}

/// The second daemon of a restart test: the parent's runtime, agent and
/// bus again, over the same data.
async fn restarted_side(app: &Arc<Engine>, parent_id: &str, agent: Option<&str>) {
    install_test_runtime(app, parent_id).await;
    if let Some(agent) = agent {
        register_test_agent(app, parent_id, agent).await;
    }
    app.sessions
        .insert_bus(parent_id.to_string(), Arc::new(SessionBus::new(parent_id)))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_releases_a_parent_wait_without_claiming_child_results() {
    let (provider, requests) =
        FnProvider::new(|_, _| tool_calls(&[("waiter", "wait", json!({"timeout_ms":60000}))]));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let turn = daemon_turn(&s, "wait");
    tokio::pin!(turn);
    let ready = until("the wait request", || !requests.lock().unwrap().is_empty());
    tokio::select! {
        () = &mut turn => panic!("wait ended before restart"),
        () = ready => {}
    }
    let epoch = s.app.begin_swap().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), turn)
        .await
        .unwrap();
    let (output, error) = s.result_of("waiter").await;
    assert!(!error, "{output}");
    assert!(output.contains("restart"), "{output}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    s.app.reopen_handoff(epoch).unwrap();
}

/// A restart interrupts neither a shell command nor the pairing of its
/// tool call with its result. Exercise cancellation on the original engine
/// and restoration onto a fresh engine over the same session store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swap_pauses_a_background_child_between_requests_and_continues_once() {
    for replace in [false, true] {
        let dir = scratch_dir();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let (provider, requests) = FnProvider::new(|n, request| {
            let child = request
                .system
                .iter()
                .any(|block| block.text.contains("Carry out the assigned task"));
            if n == 0 {
                tool_calls(&[(
                    "delegate",
                    "spawn",
                    json!({"task":"check", "background":true}),
                )])
            } else if child && result_in(request, "hold").is_none() {
                tool_calls(&[(
                    "hold",
                    "shell",
                    json!({
                        "command": "touch started; while [ ! -f gate ]; do sleep 0.01; done; echo checked"
                    }),
                )])
            } else {
                text(if child { "child finished" } else { "noted" })
            }
        });
        let s = test_session(config.clone(), provider.clone(), "dangerous", "").await;
        daemon_turn(&s, "delegate").await;
        until("the child to start its tool", || {
            s.work.join("started").exists()
        })
        .await;
        let id = s.app.spawns.running_background(&s.id).pop().unwrap();
        let epoch = s.app.begin_swap().unwrap();
        s.app.expect_parked_outcome(43);
        std::fs::write(s.work.join("gate"), "").unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            s.app
                .drain_swap(epoch, std::time::Duration::from_secs(1), |_, _| {}),
        )
        .await
        .expect("drain hung")
        .unwrap();
        let paused = s.app.spawns.view(&id).unwrap();
        assert!(paused.reported);
        assert_eq!(paused.outcome.unwrap().status, AgentNoticeStatus::Cancelled);
        assert!(!s.app.owner_stopped(&id).await);
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| result_in(r, "hold").is_some())
                .count(),
            0
        );
        let app = if replace {
            restart_daemon(s.app).await;
            let next = Arc::new(build_engine(config).unwrap());
            next.set_provider_for_test(provider).await;
            next.expect_parked_outcome(43);
            next.record_handoff_continuation(43, None).await.unwrap();
            next
        } else {
            s.app.reopen_handoff(epoch).unwrap();
            s.app
        };
        let outcome = crate::ParkedOutcome::new("done", !replace).of(43);
        app.finish_parked(&outcome).await.unwrap();
        until("the same child to finish", || {
            app.spawns
                .view(&id)
                .and_then(|r| r.outcome)
                .is_some_and(|r| r.output == "child finished")
        })
        .await;
        app.finish_parked(&outcome).await.unwrap();
        let replies: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| result_in(r, "hold"))
            .collect();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].0.contains("checked") && !replies[0].1);
    }
}

/// A resume ask for `name` carrying `task`.
fn resume_ask(name: impl Into<String>, task: &str) -> crate::spawn::ResumeAsk {
    crate::spawn::ResumeAsk {
        effort: None,
        write_refusals: Default::default(),
        name: name.into(),
        task: task.to_string(),
        agent: None,
        output_schema: None,
        workspace_roots: Vec::new(),
        refuse_owner_stopped: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_effort_reaches_the_provider_and_persists_across_resumes() {
    use rb_schema::model::ReasoningEffort::{High, Low, Max, Off};
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "start",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "inspect", "effort": "off" }),
        )]),
        ("lead", 2 | 4) => {
            let mut input = json!({ "resume": spawn_ids_in(request)[0], "background": false, "task": "continue" });
            if n == 2 {
                input["effort"] = json!("max");
            }
            let id = if n == 2 { "override" } else { "keep" };
            tool_calls(&[(id, "spawn", input)])
        }
        _ => text("done"),
    });
    // Save the requested level. Only provider requests are bounded.
    let config = fake_config();
    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        r#"rb.providers.register("anthropic", {
            models = { ["claude-sonnet-4-5"] = { efforts = { "off", "low", "high" } } },
        })"#,
    )
    .unwrap();
    let s = test_session(config, provider, "dangerous", "").await;
    let mut scout = agent("scout", &[], SpawnAllowList::None, 0);
    scout.model.reasoning_effort = Some(Low);
    define(&s, scout).await;
    for expected in [Off, Max, Max] {
        daemon_turn(&s, "go").await;
        assert_eq!(
            saved_child(&s.app, &s.id).await.reasoning_effort,
            Some(expected)
        );
    }
    let efforts: Vec<_> = child_requests(&requests, &s.id)
        .iter()
        .map(|request| request.reasoning_effort)
        .collect();
    assert_eq!(efforts, [Off, High, High]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_effort_inherits_the_session_choice_and_rejects_invalid_levels() {
    use rb_schema::model::ReasoningEffort::High;
    let (provider, requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[
            (
                "inherit",
                "spawn",
                json!({ "agent": "scout", "background": false, "task": "inspect" }),
            ),
            (
                "bad",
                "spawn",
                json!({ "agent": "scout", "task": "inspect", "effort": "fast" }),
            ),
            (
                "bad-resume",
                "spawn",
                json!({ "resume": "scout", "task": "continue", "effort": false }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;
    s.handle.lock().await.reasoning_effort = Some(High);
    daemon_turn(&s, "go").await;
    for id in ["bad", "bad-resume"] {
        let (output, error) = s.result_of(id).await;
        assert!(error && output.contains("effort must be"), "{output}");
    }
    let children = child_requests(&requests, &s.id);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].reasoning_effort, High);
    assert_eq!(
        saved_child(&s.app, &s.id).await.reasoning_effort,
        Some(High)
    );
}

/// `spawn` with `resume` runs another turn of a finished child in its own
/// session, with its history: the same spawn_id, the same alias, another
/// answer, and a transcript that keeps the first run's messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_runs_another_turn_of_the_child_in_its_own_session() {
    let (provider, _requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
        )]),
        // The round that carries the spawn's result ends the first turn.
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            assert_eq!(ids.len(), 1, "the first run was answered");
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "also handle CRLF line endings" }),
            )])
        }
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error, "{output}");
    let first: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(first["status"], "completed", "{output}");
    let id = first["spawn_id"].as_str().unwrap().to_string();
    let texts = transcript_texts(&saved_child(&s.app, &s.id).await);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[0], "map the parser");

    daemon_turn(&s, "one more").await;
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(!is_error, "{output}");
    let second: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(second["spawn_id"], id, "the resume keeps the child's id");
    assert_eq!(second["alias"], "map-parser", "{output}");
    assert_eq!(second["agent"], "scout", "{output}");
    assert_eq!(second["status"], "completed", "{output}");
    assert_eq!(second["is_error"], false, "{output}");
    assert_eq!(second["output"], "scouted", "{output}");

    // The child's own session: the first run's messages, then the new task
    // and its answer — one history, appended to. (The resume marker a
    // client sees is display-only; the transcript keeps the messages.)
    let texts = transcript_texts(&saved_child(&s.app, &s.id).await);
    assert_eq!(
        texts,
        vec![
            "map the parser",
            "scouted",
            "also handle CRLF line endings",
            "scouted"
        ],
        "{texts:?}"
    );

    // One roster row for the child, finished again, alias kept.
    let rows: Vec<_> = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .filter(|row| row.run_id == id)
        .collect();
    assert_eq!(rows.len(), 1, "the reopened run replaced its row");
    assert_eq!(rows[0].alias, "map-parser");
    assert_eq!(rows[0].status, rb_ipc::AgentRunStatus::Succeeded);
}

/// A child that is still running is not resumable: the refusal says to wait
/// or stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_refuses_while_the_child_is_still_running() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let (provider, _requests) = per_agent(move |who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "task": "wait one", "background": true }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "task": "more work" }),
            )])
        }
        ("lead", 3) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[("call-cancel", "spawn_cancel", json!({ "ids": [ids[0]] }))])
        }
        ("scout", 0) => tool_calls(&[("call-sleep", "shell", json!({ "command": command }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &["shell"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "start it").await;
    until("the child's command to start", || running(&sleep)).await;
    daemon_turn(&s, "resume it").await;
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("is still running")
            && output.contains("wait")
            && output.contains("spawn_cancel"),
        "{output}"
    );

    daemon_turn(&s, "stop it").await;
    let (output, is_error) = s.result_of("call-cancel").await;
    assert!(!is_error, "{output}");
    until("the child's command to be gone", || !running(&sleep)).await;
}

/// A background resume answers the launch shape at once and its end reaches
/// the parent as a background child's does: a notice with its next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_resume_answers_running_and_reports_its_end() {
    let (provider, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({
                    "resume": ids[0],
                    "task": "also handle CRLF line endings"
                }),
            )])
        }
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    daemon_turn(&s, "resume it").await;
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(!is_error, "{output}");
    let launched: serde_json::Value = serde_json::from_str(&output).expect("json");
    assert_eq!(
        launched,
        json!({ "spawn_id": launched["spawn_id"], "alias": "map-parser", "status": "running" }),
        "{output}"
    );
    let id = launched["spawn_id"].as_str().unwrap().to_string();

    until("the resumed run's end to reach the parent", || {
        requests_of(&requests, "lead")
            .iter()
            .any(|request| !notices_in(request).is_empty())
    })
    .await;
    let lead_requests = requests_of(&requests, "lead");
    let wake = lead_requests
        .iter()
        .rev()
        .find(|request| !notices_in(request).is_empty())
        .unwrap();
    let notices = notices_in(wake);
    assert_eq!(notices.len(), 1, "one notice");
    let notice = &notices[0];
    assert!(notice.contains(r#"alias="map-parser""#), "{notice}");
    assert!(notice.contains(r#"status="completed""#), "{notice}");
    let payload = notice
        .split("Result payload:\n")
        .nth(1)
        .and_then(|body| body.split("\n</agent>").next())
        .expect("the payload in the notice");
    let payload: serde_json::Value = serde_json::from_str(payload).expect("payload json");
    assert_eq!(payload["spawn_id"], id.as_str(), "{notice}");
    assert_eq!(payload["output"], "scouted", "{notice}");

    // The child ran twice, in one session.
    let texts = transcript_texts(&saved_child(&s.app, &s.id).await);
    assert!(
        texts.iter().any(|t| t == "map the parser")
            && texts
                .iter()
                .any(|t| t.contains("also handle CRLF line endings")),
        "{texts:?}"
    );
}

/// Fork is fixed from the first run, and an unknown child is named as such.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_keeps_the_kind_of_child_the_first_run_ran() {
    // The fork replays the parent's prompt, so its requests count as the
    // lead's: the round to resume on is the one that carries both spawn
    // results, told apart by what it holds.
    let (provider, _requests) = per_agent(|who, n, request| {
        let answered = |id: &str| result_in(request, id).is_some();
        match (who, n) {
            ("lead", 0) => tool_calls(&[
                (
                    "call-task",
                    "spawn",
                    json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
                ),
                (
                    "call-fork",
                    "spawn",
                    json!({ "agent": "fork", "background": false, "task": "the side task" }),
                ),
            ]),
            ("scout", _) => text("scouted"),
            // A fork replays the parent's prompt, so its requests count
            // as the lead's too, and inside a fork every spawn call
            // answers "Started in another fork." — no payloads. The round
            // to resume on is the parent's own: it carries both results.
            _ if who == "lead" && spawn_ids_in(request).len() == 2 && !answered("call-as-fork") => {
                let ids = spawn_ids_in(request);
                tool_calls(&[
                    (
                        "call-as-fork",
                        "spawn",
                        json!({ "resume": ids[0], "task": "more", "agent": "fork" }),
                    ),
                    (
                        "call-as-task",
                        "spawn",
                        json!({ "resume": ids[1], "task": "more", "agent": "scout" }),
                    ),
                    (
                        "call-unknown",
                        "spawn",
                        json!({ "resume": "no-such-child", "task": "more" }),
                    ),
                ])
            }
            _ => text("done"),
        }
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    daemon_turn(&s, "resume them").await;
    let (output, is_error) = s.result_of("call-as-fork").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("ran as a task agent, not a fork") && output.contains("scout"),
        "{output}"
    );
    let (output, is_error) = s.result_of("call-as-task").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("ran as a fork of its parent's transcript"),
        "{output}"
    );
    let (output, is_error) = s.result_of("call-unknown").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("unknown spawn_id or alias: no-such-child"),
        "{output}"
    );
}

/// A resumed child's mailbox reopens: `agent_send` addresses it again while
/// it runs, and the message reaches its next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_send_reaches_a_resumed_child_through_its_reopened_mailbox() {
    struct PausedResume {
        inner: Arc<FnProvider>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        worker_requests: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for PausedResume {
        async fn send(
            &self,
            request: ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            if who(&request) == "worker"
                && self
                    .worker_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.send(request).await
        }
    }
    let (inner, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "worker", "background": false, "task": "inspect", "title": "Inspect module" }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({
                    "resume": ids[0],
                    "task": "also handle CRLF line endings",
                    "background": true
                }),
            )])
        }
        ("worker", 0) => text("first done"),
        ("worker", _) => text("resumed done"),
        _ => text("done"),
    });
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let s = test_session(
        fake_config(),
        Arc::new(PausedResume {
            inner,
            entered: entered.clone(),
            release: release.clone(),
            worker_requests: Default::default(),
        }),
        "dangerous",
        "",
    )
    .await;
    define(&s, agent("worker", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    daemon_turn(&s, "resume it").await;
    tokio::time::timeout(Duration::from_secs(20), entered.notified())
        .await
        .expect("the resumed run started");
    let rows = s.app.spawns.runs_of(&s.id);
    let running: Vec<_> = rows.iter().filter(|row| row.outcome.is_none()).collect();
    assert_eq!(running.len(), 1, "one live run of the child");
    let id = running[0].id.clone();

    // The mailbox is open again: the parent's message is queued for the
    // run the resume reopened.
    let send = rb_schema::agent_message::AgentSend {
        action_id: "guidance".into(),
        target: rb_schema::agent_message::AgentMessageTarget::Run { run_id: id.clone() },
        message: "also cover CRLF".into(),
        delivery: rb_schema::agent_message::AgentMessageDelivery::Queue,
    };
    let receipt = tokio::time::timeout(Duration::from_secs(2), s.app.agent_send(&s.id, send))
        .await
        .expect("the reopened mailbox accepts the message")
        .unwrap();
    assert_eq!(
        receipt.status,
        rb_schema::agent_message::AgentMessageStatus::Queued
    );

    release.notify_one();
    until("the resumed child to take its followup request", || {
        requests_of(&requests, "worker").len() == 3
    })
    .await;
    let followup = &requests_of(&requests, "worker")[2];
    assert!(
        followup.messages.iter().any(|m| m.content.iter().any(
            |block| matches!(block, ContentBlock::Reminder { kind, text, .. }
                if kind == "agent_message" && text.contains("also cover CRLF"))
        )),
        "the message reached the resumed child's next request"
    );
}

/// After a daemon restart the roster is empty: the resume finds the child on
/// disk, by its session id and by the alias its spawn recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_finds_the_child_after_a_daemon_restart_by_id_and_alias() {
    let dir = scratch_dir();
    let first = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&first).await;
    let parent_id = parent_ready_to_spawn(&first, "explore-test").await;
    let mut children = Vec::new();
    for (agent, title, task) in [
        ("explore-test", "Fix parser", "fix the parser"),
        ("explore-test", "Map routes", "map the routes"),
    ] {
        let result = first
            .clone()
            .spawn_child(SpawnRequest {
                write_refusals: Default::default(),
                parent_session_id: parent_id.clone(),
                agent: agent.into(),
                task: task.into(),
                cwd: scratch_dir(),
                title: Some(title.into()),
                mode_override: Some("dangerous".into()),
                provider_override: None,
                model_override: None,
                effort: None,
                surface: rb_agent::agents::SpawnSurface::Inline,
                workspace_roots: Vec::new(),
                parent_tool_use_id: None,
                output_schema: None,
                isolation: None,
            })
            .await
            .expect("spawn_child");
        assert_eq!(result.output, "ack");
        children.push((result.child_session_id, title, task));
    }
    restart_daemon(first).await;

    let second = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&second).await;
    restarted_side(&second, &parent_id, Some("explore-test")).await;

    let parent = second.top_level_spawn_context(&parent_id).await.unwrap();
    // By session id...
    let (id, _, _) = &children[0];
    let result = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask(id.clone(), "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("resume by id");
    assert_eq!(result.child_session_id, *id, "the same session runs on");
    assert_eq!(result.agent, "explore-test");
    assert_eq!(result.output, "ack");
    assert_eq!(result.alias, "fix-parser", "the first run's alias stands");
    // ...and by the alias the first run had.
    let (id, _, _) = &children[1];
    let result = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask("map-routes", "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("resume by alias");
    assert_eq!(result.child_session_id, *id, "the alias found the child");

    for (id, _, task) in &children {
        let record = second.store().load(id).await.unwrap();
        let texts = transcript_texts(&record);
        let at = |needle: &str| texts.iter().position(|t| t == needle);
        let first = at(task).expect("the first run's task stays");
        let second_task = at("one more").expect("the resume's task");
        assert!(first < second_task, "one history, appended to: {texts:?}");
        assert_eq!(texts.last().unwrap(), "ack");
    }
}

/// The authority is re-derived under current policy: an agent whose
/// definition is gone names it and refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_is_refused_when_the_agents_definition_is_gone() {
    let dir = scratch_dir();
    let first = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&first).await;
    let parent_id = parent_ready_to_spawn(&first, "explore-test").await;
    let result = first
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "explore-test".into(),
            task: "look".into(),
            cwd: scratch_dir(),
            title: Some("Look around".into()),
            mode_override: Some("dangerous".into()),
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    restart_daemon(first).await;

    let second = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&second).await;
    restarted_side(&second, &parent_id, None).await;
    // No agent registered this time.
    let parent = second.top_level_spawn_context(&parent_id).await.unwrap();
    let error = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask(result.child_session_id.clone(), "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("the agent is gone");
    assert!(
        error.to_string().contains("unknown agent") && error.to_string().contains("explore-test"),
        "{error:#}"
    );
}

/// The child's provider is gone: the run falls back by the normal resolution
/// order and the payload says which it ran on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_falls_back_when_the_saved_provider_is_gone() {
    let dir = scratch_dir();
    let first = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic", "zai"]))
            .expect("build_engine"),
    );
    install_echo_provider(&first).await;
    let parent_id = parent_ready_to_spawn(&first, "explore-test").await;
    // The parent runs on zai through the echo handle, so the child is saved
    // on a provider the second daemon will not have.
    first
        .providers
        .select(
            &parent_id,
            crate::providers::ProviderSlot {
                provider: Arc::new(EchoProvider),
                name: "zai".into(),
                model: "glm-4.7".into(),
            },
        )
        .await;
    let result = first
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "explore-test".into(),
            task: "look".into(),
            cwd: scratch_dir(),
            title: Some("Look around".into()),
            mode_override: Some("dangerous".into()),
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    let child = result.child_session_id.clone();
    let saved = first.store().load(&child).await.unwrap();
    assert_eq!(saved.provider_name, "zai");
    drop(saved);
    restart_daemon(first).await;

    let second = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&second).await;
    restarted_side(&second, &parent_id, Some("explore-test")).await;
    let parent = second.top_level_spawn_context(&parent_id).await.unwrap();
    let result = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask(child.clone(), "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("the resume falls back and runs");
    assert_eq!(result.child_session_id, child);
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(
        result.output,
        "ack\n\n(resumed on anthropic/claude-sonnet-4-5: the provider and model of \
         its first run are no longer available)",
        "the payload notes the model it fell back to"
    );
    assert_eq!(
        second.store().load(&child).await.unwrap().provider_name,
        "anthropic",
        "the child now runs where the fallback put it"
    );
}

/// A child saved before spawn facts were recorded cannot be resumed: the
/// refusal says what to do instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_is_refused_for_a_child_without_spawn_facts() {
    let dir = scratch_dir();
    let first = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&first).await;
    let parent_id = parent_ready_to_spawn(&first, "explore-test").await;
    let result = first
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "explore-test".into(),
            task: "look".into(),
            cwd: scratch_dir(),
            title: Some("Look around".into()),
            mode_override: Some("dangerous".into()),
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    let child = result.child_session_id.clone();
    // Strip the spawn facts, as a child from before they were saved is.
    let mut record = first.store().load(&child).await.unwrap();
    record.spawn = None;
    first.store().save(&record).await.unwrap();
    restart_daemon(first).await;

    let second = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&second).await;
    restarted_side(&second, &parent_id, Some("explore-test")).await;
    let parent = second.top_level_spawn_context(&parent_id).await.unwrap();
    let error = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask(child, "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("no spawn facts");
    assert!(
        error
            .to_string()
            .contains("has no record of the spawn that made it")
            && error.to_string().contains("Start a new child"),
        "{error:#}"
    );
}

/// Another session's child is refused, and the owner path runs the resume in
/// the background: one action id is one resume, and only the parent's input
/// owner may ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_child_runs_in_the_background_once_per_action_id_for_the_input_owner() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;
    let parent_id = parent_ready_to_spawn(&app, "explore-test").await;
    let other_id = parent_ready_to_spawn(&app, "explore-test").await;
    let result = app
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id.clone(),
            agent: "explore-test".into(),
            task: "look".into(),
            cwd: scratch_dir(),
            title: Some("Look around".into()),
            mode_override: Some("dangerous".into()),
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    let child = result.child_session_id.clone();

    // Another parent's child: refused as such.
    let other = app.top_level_spawn_context(&other_id).await.unwrap();
    let error = app
        .clone()
        .resume_foreground(
            &other,
            &resume_ask(child.clone(), "no"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("another session's child");
    assert!(
        error.to_string().contains("another session's child"),
        "{error:#}"
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = app.get_bus(&parent_id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    assert!(owner.is_input_owner);
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let watcher = bus.attach_as(tx2, rb_ipc::ClientKind::Tui);
    assert!(!watcher.is_input_owner);

    // Only the input owner may ask.
    let error = app
        .clone()
        .resume_child(&parent_id, &child, watcher.client_id, "act-1", "one more")
        .await
        .expect_err("not the owner");
    assert!(error.to_string().contains("input ownership"), "{error:#}");

    let events = app
        .clone()
        .resume_child(&parent_id, &child, owner.client_id, "act-1", "one more")
        .await
        .expect("the owner resumes the child");
    assert!(
        events
            .iter()
            .all(|event| matches!(event, ServerEvent::RunList { .. })),
        "{events:?}"
    );
    until("the resumed run to end", || {
        app.spawns
            .view(&child)
            .is_some_and(|run| run.outcome.is_some())
    })
    .await;

    // A retry of the same action id reports the run it started and starts
    // nothing — not even when it names the same child, which once made the
    // retry a second run of it: the child's history holds the task once.
    let events = app
        .clone()
        .resume_child(&parent_id, &child, owner.client_id, "act-1", "one more")
        .await
        .expect("the retry reports the run it started");
    assert!(
        events
            .iter()
            .all(|event| matches!(event, ServerEvent::RunList { .. })),
        "{events:?}"
    );
    let record = app.store().load(&child).await.unwrap();
    let texts = transcript_texts(&record);
    assert_eq!(
        texts.iter().filter(|t| **t == "one more").count(),
        1,
        "{texts:?}"
    );

    // The parent's clients heard the run start and end.
    let mut spawned = false;
    let mut finished = false;
    while let Ok(message) = rx.try_recv() {
        for event in message.to_server_events() {
            match event {
                ServerEvent::ChildSpawned {
                    child_session_id, ..
                } if child_session_id == child => {
                    spawned = true;
                }
                ServerEvent::ChildFinished {
                    child_session_id, ..
                } if child_session_id == child => {
                    finished = true;
                }
                _ => {}
            }
        }
    }
    assert!(spawned, "ChildSpawned not broadcast");
    assert!(finished, "ChildFinished not broadcast");
}

/// Two resumes of one child in one reply run one turn, not two: the child
/// is claimed atomically before either run starts, so the second call is
/// refused while the first is going, and the child's history gains the
/// follow-up exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_resumes_of_one_child_in_one_reply_do_not_both_run() {
    let (provider, _requests) = per_agent(|who, n, request| {
        let answered = |id: &str| result_in(request, id).is_some();
        match (who, n) {
            ("lead", 0) => tool_calls(&[(
                "call-first",
                "spawn",
                json!({ "agent": "scout", "background": false, "task": "look around", "title": "Map parser" }),
            )]),
            ("scout", 0) => text("one"),
            ("scout", 1) => text("two"),
            _ if who == "lead"
                && answered("call-first")
                && !answered("call-r1")
                && !answered("call-r2") =>
            {
                let ids = spawn_ids_in(request);
                tool_calls(&[
                    (
                        "call-r1",
                        "spawn",
                        json!({ "resume": ids[0], "background": false, "task": "more" }),
                    ),
                    (
                        "call-r2",
                        "spawn",
                        json!({ "resume": ids[0], "background": false, "task": "more" }),
                    ),
                ])
            }
            _ => text("done"),
        }
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let results = [s.result_of("call-r1").await, s.result_of("call-r2").await];
    assert_eq!(
        results.iter().filter(|(_, is_error)| !is_error).count(),
        1,
        "exactly one resume runs: {results:?}"
    );
    let answered = [answer(results[0].clone()), answer(results[1].clone())];
    for (output, is_error) in answered {
        if is_error {
            // Refused as a run of the child that is already going — by the
            // gate while the winner is still preparing, by the live run
            // table entry once its run has started.
            assert!(
                output.contains("already running or being resumed")
                    || output.contains("is still running"),
                "{output}"
            );
        } else {
            assert!(output.contains("two"), "{output}");
        }
    }
    // One follow-up reached the child's history, not two.
    let record = saved_child(&s.app, &s.id).await;
    assert_eq!(
        transcript_texts(&record),
        vec!["look around", "one", "more", "two"],
    );
}

/// An IPC resume racing a tool resume of the same child is refused: the
/// run the tool call started holds the child until its session is
/// forgotten, whatever asks in the meantime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ipc_resume_racing_a_tool_resume_is_refused() {
    struct PausedChild {
        inner: Arc<FnProvider>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        child_requests: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for PausedChild {
        async fn send(
            &self,
            request: ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            if who(&request) == "scout"
                && self
                    .child_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.send(request).await
        }
    }
    let (inner, _requests) = per_agent(|who, n, request| {
        let answered = |id: &str| result_in(request, id).is_some();
        match (who, n) {
            ("lead", 0) => tool_calls(&[(
                "call-first",
                "spawn",
                json!({ "agent": "scout", "background": false, "task": "look around", "title": "Map parser" }),
            )]),
            ("scout", 0) => text("one"),
            ("scout", 1) => text("two"),
            _ if who == "lead" && answered("call-first") && !answered("call-resume") => {
                let ids = spawn_ids_in(request);
                tool_calls(&[(
                    "call-resume",
                    "spawn",
                    json!({ "resume": ids[0], "background": false, "task": "more" }),
                )])
            }
            _ => text("done"),
        }
    });
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(PausedChild {
        inner,
        entered: entered.clone(),
        release: release.clone(),
        child_requests: std::sync::atomic::AtomicUsize::new(0),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    assert!(owner.is_input_owner);

    // The parent's turn spawns the child, then resumes it; the resumed
    // run's provider request pauses, so the run is going while the IPC
    // request arrives.
    let app = s.app.clone();
    let turn_id = s.id.clone();
    let turn = tokio::spawn(async move {
        let runner = TurnRunner::new(app.clone());
        let cancel = runner.claim(&turn_id).await.expect("the slot is free");
        let bus = app.get_bus(&turn_id).await.expect("bus");
        runner
            .run(
                turn_id.clone(),
                bus,
                cancel,
                TurnWork::Message(vec![ContentBlock::Text {
                    text: "go".to_string(),
                }]),
            )
            .await;
    });
    // The resumed run's provider request pauses here; the notify wakes when
    // it has arrived, so the IPC request below lands while the run is going.
    entered.notified().await;

    let child = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "map-parser")
        .expect("the child's roster row")
        .run_id;
    let error = s
        .app
        .clone()
        .resume_child(&s.id, &child, owner.client_id, "act-race", "nope")
        .await
        .expect_err("the tool resume holds the child");
    // Refused as a run of the child that is already going — by its live run
    // table entry while the run streams, by the session gate while it is
    // still being prepared or torn down.
    assert!(
        error.to_string().contains("still running")
            || error
                .to_string()
                .contains("already running or being resumed"),
        "{error:#}"
    );

    release.notify_one();
    turn.await.expect("the parent's turn");
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(!is_error, "{output}");
    assert!(output.contains("two"), "{output}");
}

/// A resume waits until the parent's model has heard how the child's last
/// run ended. The first run is a background one whose end note is queued
/// for the parent's next provider request; a resume that ran ahead of the
/// note would leave the parent never hearing that run's end, and the two
/// runs' notes would collide on one key, losing one run's result or
/// delivering the wrong one. The second run's notice is its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_waits_for_the_parent_to_hear_the_last_run_s_end() {
    struct Held {
        inner: Arc<FnProvider>,
        lead_entered: Arc<tokio::sync::Notify>,
        lead_release: Arc<tokio::sync::Notify>,
        child_entered: Arc<tokio::sync::Notify>,
        child_release: Arc<tokio::sync::Notify>,
        lead_requests: std::sync::atomic::AtomicUsize,
        child_requests: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for Held {
        async fn send(
            &self,
            request: ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            if who(&request) == "lead"
                && self
                    .lead_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                self.lead_entered.notify_one();
                self.lead_release.notified().await;
            }
            if who(&request) == "scout"
                && self
                    .child_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 0
            {
                self.child_entered.notify_one();
                self.child_release.notified().await;
            }
            self.inner.send(request).await
        }
    }
    let (inner, requests) = per_agent(|who, n, _request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "scout",
                "task": "map the parser",
                "title": "Map parser",
                "background": true
            }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => text("noted again"),
        ("scout", 0) => text("first reply"),
        ("scout", 1) => text("second reply"),
        _ => text("done"),
    });
    let lead_entered = Arc::new(tokio::sync::Notify::new());
    let lead_release = Arc::new(tokio::sync::Notify::new());
    let child_entered = Arc::new(tokio::sync::Notify::new());
    let child_release = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(Held {
        inner,
        lead_entered: lead_entered.clone(),
        lead_release: lead_release.clone(),
        child_entered: child_entered.clone(),
        child_release: child_release.clone(),
        lead_requests: std::sync::atomic::AtomicUsize::new(0),
        child_requests: std::sync::atomic::AtomicUsize::new(0),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    assert!(owner.is_input_owner);

    // The parent's turn spawns the child in the background, and its next
    // provider request — the one the end note would ride — is held.
    let app = s.app.clone();
    let turn_id = s.id.clone();
    let turn = tokio::spawn(async move {
        let runner = TurnRunner::new(app.clone());
        let cancel = runner.claim(&turn_id).await.expect("the slot is free");
        let bus = app.get_bus(&turn_id).await.expect("bus");
        runner
            .run(
                turn_id.clone(),
                bus,
                cancel,
                TurnWork::Message(vec![ContentBlock::Text {
                    text: "go".to_string(),
                }]),
            )
            .await;
    });
    lead_entered.notified().await;
    let child = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "map-parser")
        .expect("the child's roster row")
        .run_id;

    // Let the first run finish while the parent's request is in flight, so
    // its note queues for a request that has already left: it cannot be
    // delivered until the parent's turn is over.
    child_release.notify_one();
    until("the first run to end", || {
        s.app
            .spawns
            .view(&child)
            .is_some_and(|r| r.outcome.is_some())
    })
    .await;

    // The resume is refused while the parent has not heard the end.
    let error = s
        .app
        .clone()
        .resume_child(&s.id, &child, owner.client_id, "act-heard", "again")
        .await
        .expect_err("the parent has not heard how the first run ended");
    assert!(
        error.to_string().contains("has not heard how the last run"),
        "{error:#}"
    );

    // The turn ends, the note wakes the parent and reaches the model; the
    // resume goes through now.
    lead_release.notify_one();
    turn.await.expect("the parent's turn");
    until("the first run's notice to reach the model", || {
        s.app.spawns.view(&child).is_some_and(|r| r.reported)
    })
    .await;
    s.app
        .clone()
        .resume_child(&s.id, &child, owner.client_id, "act-2", "second task")
        .await
        .expect("the second run starts");

    // The second run's own notice reaches the model, with the second run's
    // output — not dropped as a repeat of the first run's note, and not
    // mistaken for it.
    until("the second run's notice to reach the model", || {
        requests_of(&requests, "lead").iter().any(|request| {
            notices_in(request)
                .iter()
                .any(|n| n.contains("second reply"))
        })
    })
    .await;
    let with_notices: Vec<Vec<String>> = requests_of(&requests, "lead")
        .iter()
        .map(notices_in)
        .filter(|notices| !notices.is_empty())
        .collect();
    assert_eq!(with_notices.len(), 2, "one notice per run");
    assert!(
        with_notices[0]
            .iter()
            .all(|n| n.contains("first reply") && !n.contains("second reply")),
        "{with_notices:?}"
    );
    assert!(
        with_notices[1]
            .iter()
            .any(|n| n.contains("second reply") && n.contains(child.as_str())),
        "{with_notices:?}"
    );

    // The child ran twice, in one session.
    let texts = transcript_texts(&saved_child(&s.app, &s.id).await);
    assert!(
        texts.iter().any(|t| t == "first reply")
            && texts.iter().any(|t| t == "second reply")
            && texts.iter().any(|t| t == "second task"),
        "{texts:?}"
    );
}

/// An IPC resume answers while the parent's provider request is in flight.
/// The parent's turn holds its session record across a request, so reading
/// the record's workspace roots by waiting for it would leave the client's
/// request waiting out the parent's turn — forever, since the turn only
/// ends once the request goes through. The refusal has to come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ipc_resume_answers_while_the_parent_s_request_is_in_flight() {
    struct Held {
        inner: Arc<FnProvider>,
        lead_entered: Arc<tokio::sync::Notify>,
        lead_release: Arc<tokio::sync::Notify>,
        lead_requests: std::sync::atomic::AtomicUsize,
        scout_requests: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for Held {
        async fn send(
            &self,
            request: ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            if who(&request) == "lead"
                && self
                    .lead_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                self.lead_entered.notify_one();
                self.lead_release.notified().await;
            }
            if who(&request) == "scout"
                && self
                    .scout_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 0
            {
                // The child's run stays in flight, so the resume below is
                // refused for that — after the roots were read, not before.
                std::future::pending::<()>().await;
            }
            self.inner.send(request).await
        }
    }
    let (inner, _requests) = per_agent(|who, n, _request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({
                "agent": "scout",
                "task": "map the parser",
                "title": "Map parser",
                "background": true
            }),
        )]),
        ("lead", 1) => text("noted"),
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let lead_entered = Arc::new(tokio::sync::Notify::new());
    let lead_release = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(Held {
        inner,
        lead_entered: lead_entered.clone(),
        lead_release: lead_release.clone(),
        lead_requests: std::sync::atomic::AtomicUsize::new(0),
        scout_requests: std::sync::atomic::AtomicUsize::new(0),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    assert!(owner.is_input_owner);

    // The parent's second request — the one after the spawn result — is
    // held inside the provider, so the parent's turn is mid-request.
    let app = s.app.clone();
    let turn_id = s.id.clone();
    let turn = tokio::spawn(async move {
        let runner = TurnRunner::new(app.clone());
        let cancel = runner.claim(&turn_id).await.expect("the slot is free");
        let bus = app.get_bus(&turn_id).await.expect("bus");
        runner
            .run(
                turn_id.clone(),
                bus,
                cancel,
                TurnWork::Message(vec![ContentBlock::Text {
                    text: "go".to_string(),
                }]),
            )
            .await;
    });
    lead_entered.notified().await;
    let child = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "map-parser")
        .expect("the child's roster row")
        .run_id;

    // The client resumes the child while that request is in flight. The
    // call returns — refused, the child is running — instead of waiting
    // for the parent's turn to end.
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        s.app
            .clone()
            .resume_child(&s.id, &child, owner.client_id, "act-mid", "again"),
    )
    .await
    .expect("the resume answers without waiting out the parent's turn")
    .expect_err("the child is still running");
    assert!(
        error.to_string().contains("is still running")
            || error
                .to_string()
                .contains("already running or being resumed"),
        "{error:#}"
    );

    lead_release.notify_one();
    turn.await.expect("the parent's turn");
}

/// A client resumes only the children of a top-level session. A session
/// that is itself a child runs under its parent's authority; resuming its
/// children over IPC would re-derive that authority from the top of the
/// tree, as though the child were the lead — a fresh depth, the lead's
/// tools, its own budget. The refusal comes before anything else, so it
/// names the authority even when the child-parent's session is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ipc_resume_of_a_child_s_children_is_refused() {
    let (provider, _requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-middle",
            "spawn",
            json!({ "agent": "middle", "background": false, "task": "run the middle", "title": "Middle" }),
        )]),
        ("middle", 0) => tool_calls(&[(
            "call-leaf",
            "spawn",
            json!({ "agent": "leaf", "task": "leaf task", "title": "Leaf work" }),
        )]),
        ("leaf", 0) => text("leaf done"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("middle", &[], SpawnAllowList::All, 10)).await;
    define(&s, agent("leaf", &[], SpawnAllowList::None, 0)).await;
    daemon_turn(&s, "go").await;

    let middle = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "middle")
        .expect("the middle child")
        .run_id;
    let leaf = s
        .app
        .spawns
        .roster_of(&middle)
        .into_iter()
        .find(|row| row.alias == "leaf-work")
        .expect("the middle's child")
        .run_id;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);

    // The child-parent's own session is closed by its run; the refusal
    // still names the authority, not a missing parent.
    let error = s
        .app
        .clone()
        .resume_child(&middle, &leaf, owner.client_id, "act-3", "again")
        .await
        .expect_err("a child's children are not resumed over IPC");
    assert!(
        error
            .to_string()
            .contains("only a top-level session's children may be resumed from a client"),
        "{error:#}"
    );

    // The top-level session's own children still are.
    s.app
        .clone()
        .resume_child(&s.id, &middle, owner.client_id, "act-3b", "again")
        .await
        .expect("a top-level session resumes its child over IPC");
}

/// Wait until no trace of the session `id` is live: record, bus, runtime.
/// A finished child's teardown runs in a task of its own, so this is the
/// "the run is fully gone" a next resume waits for.
async fn until_forgotten(app: &Arc<Engine>, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.get_session(id).await.is_some()
        || app.get_bus(id).await.is_some()
        || app.get_runtime(id).await.is_some()
    {
        assert!(
            Instant::now() < deadline,
            "session {id} was never forgotten"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The id and status of the spawn tool call `call` answered with.
async fn spawn_result_of(s: &TestSession, call: &str) -> serde_json::Value {
    let (output, is_error) = s.result_of(call).await;
    assert!(!is_error, "{output}");
    serde_json::from_str(&output).expect("the spawn payload")
}

/// Wait until the saved transcript of the session `child` ends with these
/// texts, read without touching its lock, so a run of it can be going.
async fn until_child_texts(app: &Arc<Engine>, child: &str, suffix: &[&str]) {
    until_child_texts_besides(app, child, suffix, None).await;
}

/// [`until_child_texts`] with every `skip` text left out of the transcript
/// before it is compared.
async fn until_child_texts_besides(
    app: &Arc<Engine>,
    child: &str,
    suffix: &[&str],
    skip: Option<&str>,
) {
    let want: Vec<String> = suffix.iter().map(|text| text.to_string()).collect();
    let texts = |record: &SessionRecord| {
        transcript_texts(record)
            .into_iter()
            .filter(|text| Some(text.as_str()) != skip)
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(record) = app.store().peek(child).await
            && texts(&record).ends_with(&want)
        {
            return;
        }
        if Instant::now() >= deadline {
            let texts = app
                .store()
                .peek(child)
                .await
                .map(|record| texts(&record))
                .unwrap_or_default();
            panic!("the session never ended with {want:?}; it holds {texts:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A turn cancelled while its resume tool call was still preparing the run
/// — here parked in an `agent.spawn` command hook that outlasts the
/// executor's cancel grace — does not strand the child. The executor gives
/// a cancelled tool call its grace, then drops its future; the child's
/// claim goes with the future, so the child can be resumed again instead of
/// holding "already running" until the daemon restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_resume_does_not_strand_the_child() {
    // A command hook that parks the prepare in a process: a turn's cancel
    // cannot cut it short the way it interrupts a Lua handler, and the
    // abandoned wait kills its process group. It tells the test it is
    // running through a fifo, then waits for nothing but that kill.
    let fifo = scratch_dir().join("hook-running");
    let made = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: `made` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(made.as_ptr(), 0o600) }, 0);
    // The first spawn goes through, the resume's parks, and the resume after
    // the cancel goes through again.
    let (seen, parked) = (
        scratch_dir().join("hook-seen"),
        scratch_dir().join("hook-parked"),
    );
    let slow_hook = format!(
        "rb.hooks.register_command({{ id = 'slow-spawn', event = 'agent.spawn', \
         command = 'if [ ! -e {seen} ]; then touch {seen}; \
         elif [ ! -e {parked} ]; then touch {parked}; echo up > {fifo}; exec sleep 86400; fi' }})",
        seen = seen.display(),
        parked = parked.display(),
        fifo = fifo.display()
    );
    let slow_hook = slow_hook.as_str();
    let (provider, _requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "more work" }),
            )])
        }
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", slow_hook).await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let child = spawn_result_of(&s, "call-spawn").await["spawn_id"]
        .as_str()
        .expect("the spawn id")
        .to_string();
    until_forgotten(&s.app, &child).await;

    // The cancel lands while the prepare is parked in the hook, which never
    // ends on its own, so it outlasts any grace.
    s.app.set_cancel_grace_for_test(Duration::from_millis(50));
    let runner = TurnRunner::new(s.app.clone());
    let slot = runner.claim(&s.id).await.expect("the slot is free");
    let cancel = slot.token().clone();
    let app = s.app.clone();
    let turn_id = s.id.clone();
    let turn = tokio::spawn(async move {
        let bus = app.get_bus(&turn_id).await.expect("bus");
        runner
            .run(
                turn_id.clone(),
                bus,
                slot,
                TurnWork::Message(vec![ContentBlock::Text {
                    text: "again".to_string(),
                }]),
            )
            .await;
    });
    // Open the fifo: the hook writes to it once it is running.
    tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || std::fs::read(fifo)),
    )
    .await
    .expect("the hook started")
    .unwrap()
    .unwrap();
    cancel.cancel();
    turn.await.expect("the cancelled turn ends");
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(is_error, "{output}");
    assert!(output.contains("interrupted"), "{output}");

    // The dropped future took the claim with it, so the child is resumable
    // again at once — no daemon restart needed.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    assert!(owner.is_input_owner);
    s.app
        .clone()
        .resume_child(
            &s.id,
            &child,
            owner.client_id,
            "act-after-cancel",
            "try again",
        )
        .await
        .expect("the cancelled resume released the child");
    until_child_texts(
        &s.app,
        &child,
        &["map the parser", "scouted", "try again", "scouted"],
    )
    .await;
}

/// A foreground resume survives a parent interruption, reports once and
/// releases its session for another resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_foreground_resume_reports_its_result() {
    struct Held {
        inner: Arc<FnProvider>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        scout_requests: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for Held {
        async fn send(
            &self,
            request: ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            if who(&request) == "scout"
                && self
                    .scout_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 1
            {
                // Hold the resumed run until the parent has detached.
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.send(request).await
        }
    }
    let (inner, requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "more work" }),
            )])
        }
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(Held {
        release: release.clone(),
        inner,
        entered: entered.clone(),
        scout_requests: std::sync::atomic::AtomicUsize::new(0),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let child = spawn_result_of(&s, "call-spawn").await["spawn_id"]
        .as_str()
        .expect("the spawn id")
        .to_string();
    until_forgotten(&s.app, &child).await;

    // The parent's next turn resumes the child; the child's request parks
    // inside the provider, so the run is going when the turn is cancelled.
    let runner = TurnRunner::new(s.app.clone());
    let slot = runner.claim(&s.id).await.expect("the slot is free");
    let cancel = slot.token().clone();
    let app = s.app.clone();
    let turn_id = s.id.clone();
    let turn = tokio::spawn(async move {
        let bus = app.get_bus(&turn_id).await.expect("bus");
        runner
            .run(
                turn_id.clone(),
                bus,
                slot,
                TurnWork::Message(vec![ContentBlock::Text {
                    text: "again".to_string(),
                }]),
            )
            .await;
    });
    entered.notified().await;
    cancel.cancel();
    turn.await.expect("the cancelled turn ends");

    let run = s.app.spawns.view(&child).unwrap();
    assert!(run.background && run.outcome.is_none());
    assert_eq!(spawn_result_of(&s, "call-resume").await["spawn_id"], child);
    release.notify_one();
    until("the resumed child's completion notice", || {
        requests_of(&requests, "lead")
            .last()
            .is_some_and(|request| {
                let notices = notices_in(request);
                notices.len() == 1 && notices[0].contains("scouted")
            })
    })
    .await;
    until_forgotten(&s.app, &child).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    s.app
        .clone()
        .resume_child(
            &s.id,
            &child,
            owner.client_id,
            "act-after-abandon",
            "try again",
        )
        .await
        .expect("the abandoned run released the child");
    until_child_texts(
        &s.app,
        &child,
        &["more work", "scouted", "try again", "scouted"],
    )
    .await;
}

/// A session's close takes the claims of its children with it: a claim
/// nothing will release — the shape an abandoned or panicked run leaves —
/// must not hold its child out of every later resume until the daemon
/// restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_session_frees_the_claims_of_its_children() {
    let (provider, _) = per_agent(|_, _, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    // A run of the session, and a claim of it nothing drops.
    let child = uuid::Uuid::new_v4().to_string();
    s.app.spawns.register(
        &child,
        &s.id,
        &s.id,
        "scout",
        "held",
        true,
        CancellationToken::new(),
        Default::default(),
    );
    let claim = s.app.spawns.claim_child_run(&child);
    assert!(
        s.app.spawns.try_claim_child_run(&child).is_none(),
        "the claim holds the child"
    );

    s.app
        .close_session(&s.id)
        .await
        .expect("the session closes");

    let again = s.app.spawns.try_claim_child_run(&child);
    assert!(
        again.is_some(),
        "closing the session freed its child's claim"
    );
    drop(again);
    drop(claim);
}

/// A claim whose gate a session's close cleared, and that a new claim then
/// took, frees nothing when it is dropped at last: the apply that held it
/// across the close would otherwise give away the gate of the run that
/// claimed the child after it, and a second run could start over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_cleared_by_a_close_never_frees_the_next_claim() {
    let (provider, _) = per_agent(|_, _, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let child = uuid::Uuid::new_v4().to_string();
    s.app.spawns.register(
        &child,
        &s.id,
        &s.id,
        "scout",
        "held",
        true,
        CancellationToken::new(),
        Default::default(),
    );
    // An apply's claim, held while the parent closes.
    let apply = s
        .app
        .spawns
        .try_claim_child_run(&child)
        .expect("the apply claims the child");
    s.app
        .close_session(&s.id)
        .await
        .expect("the session closes");
    // A new claimant takes the child, then the apply ends.
    let next = s
        .app
        .spawns
        .try_claim_child_run(&child)
        .expect("the close freed the gate");
    drop(apply);
    assert!(
        s.app.spawns.try_claim_child_run(&child).is_none(),
        "the old claim's release left the new claim's gate alone"
    );
    drop(next);
    assert!(
        s.app.spawns.try_claim_child_run(&child).is_some(),
        "the new claim's own release frees it"
    );
}

/// The child-parent check of an IPC resume never fails open: a parent whose
/// record cannot be read — here a child-parent whose log is broken —
/// refuses the resume instead of skipping the check and carrying on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_refuses_when_the_child_parent_s_record_cannot_be_read() {
    let (provider, _requests) = per_agent(|who, n, _| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-middle",
            "spawn",
            json!({ "agent": "middle", "background": false, "task": "run the middle", "title": "Middle" }),
        )]),
        ("middle", 0) => tool_calls(&[(
            "call-leaf",
            "spawn",
            json!({ "agent": "leaf", "task": "leaf task", "title": "Leaf work" }),
        )]),
        ("leaf", 0) => text("leaf done"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("middle", &[], SpawnAllowList::All, 10)).await;
    define(&s, agent("leaf", &[], SpawnAllowList::None, 0)).await;
    daemon_turn(&s, "go").await;

    let middle = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "middle")
        .expect("the middle child")
        .run_id;
    let leaf = s
        .app
        .spawns
        .roster_of(&middle)
        .into_iter()
        .find(|row| row.alias == "leaf-work")
        .expect("the middle's child")
        .run_id;
    until_forgotten(&s.app, &middle).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);

    // The child-parent's record cannot be read, so whether it is itself a
    // child cannot be checked: the resume refuses rather than pass.
    let log = s
        .app
        .store()
        .session_dir(&middle)
        .expect("the middle session on disk")
        .join("log.jsonl");
    std::fs::write(&log, b"not a session log\n").expect("break the middle's log");
    let error = s
        .app
        .clone()
        .resume_child(&middle, &leaf, owner.client_id, "act-b", "again")
        .await
        .expect_err("an unreadable record refuses the resume");
    assert!(
        error
            .to_string()
            .contains("could not be read to check whether it is itself a child"),
        "{error:#}"
    );
}

/// A run that fails to start — the child's session cannot be locked for its
/// first save — releases its claim only once the half-built session's
/// teardown has finished, and the child runs again after the fault is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_start_releases_the_child_once_its_session_is_forgotten() {
    let (provider, _requests) = per_agent(|who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "map the parser", "title": "Map parser" }),
        )]),
        ("lead", 1) => text("noted"),
        ("lead", 2) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                "call-resume",
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "more work" }),
            )])
        }
        ("scout", _) => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, agent("scout", &[], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let child = spawn_result_of(&s, "call-spawn").await["spawn_id"]
        .as_str()
        .expect("the spawn id")
        .to_string();
    until_forgotten(&s.app, &child).await;
    let lock = s
        .app
        .store()
        .session_dir(&child)
        .expect("the child's session on disk")
        .join("lock");
    // A directory where the session's lock file belongs: the first save
    // cannot take the lock, for any user, root included.
    let aside = lock.with_file_name("lock.aside");
    std::fs::rename(&lock, &aside).expect("set the child's lock file aside");
    std::fs::create_dir(&lock).expect("put a directory where the lock file was");

    // The resume starts a run whose first save of the child's session
    // fails: the run reports that it could not start.
    daemon_turn(&s, "again").await;
    let (output, is_error) = s.result_of("call-resume").await;
    assert!(is_error, "{output}");
    assert!(output.contains("could not start"), "{output}");
    // The half-built session is taken down and the claim with it.
    until_forgotten(&s.app, &child).await;

    // The fault gone, the child takes another turn.
    std::fs::remove_dir(&lock).expect("remove the directory");
    std::fs::rename(&aside, &lock).expect("put the child's lock file back");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let owner = bus.attach_as(tx, rb_ipc::ClientKind::Tui);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match s
            .app
            .clone()
            .resume_child(&s.id, &child, owner.client_id, "act-c", "try again")
            .await
        {
            Ok(_) => break,
            Err(error) => {
                assert!(Instant::now() < deadline, "never resumed: {error:#}");
                assert!(
                    error
                        .to_string()
                        .contains("already running or being resumed"),
                    "{error:#}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
    until_child_texts(&s.app, &child, &["try again", "scouted"]).await;
}

/// A directory the child's first run was granted is not standing authority:
/// a resume takes the parent's workspace roots as they stand now, the way a
/// fresh spawn does, so a read the old root covered is outside the
/// workspace again unless the parent still grants it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_does_not_carry_the_child_s_old_directory_grants() {
    let outside = tempfile::tempdir().expect("temp dir");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "kept\n").expect("write the file");
    let file = secret.to_string_lossy().to_string();
    let (provider, requests) = per_agent(move |who, n, request| match (who, n) {
        ("lead", 0) => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "agent": "scout", "background": false, "task": "look", "title": "Map parser" }),
        )]),
        ("lead", n) if (1..=2).contains(&n) => {
            let ids = spawn_ids_in(request);
            tool_calls(&[(
                if n == 1 {
                    "call-resume"
                } else {
                    "call-resume-2"
                },
                "spawn",
                json!({ "resume": ids[0], "background": false, "task": "read the secret" }),
            )])
        }
        ("scout", 1) | ("scout", 2) => tool_calls(&[(
            if n == 1 { "call-read" } else { "call-read-2" },
            "read_file",
            json!({ "path": file }),
        )]),
        ("scout", 0) => text("one"),
        _ => text("done"),
    });
    // A denial of the path scope, so a read outside the workspace is
    // refused outright instead of asking a parent that would grant it.
    let lua = r#"
local allow = rb.permissions.get_mode("dangerous")
allow:deny({ id = "deny-scope", when = { tool = "path_scope" } })
"#;
    let s = test_session(fake_config(), provider, "dangerous", lua).await;
    define(&s, agent("scout", &["read_file"], SpawnAllowList::None, 0)).await;

    daemon_turn(&s, "go").await;
    let child = s
        .app
        .spawns
        .roster_of(&s.id)
        .into_iter()
        .find(|row| row.alias == "map-parser")
        .expect("the child's roster row")
        .run_id;
    // A root the first run's approvals added, as the child's saved record
    // holds it.
    let mut record = s.app.store().load(&child).await.unwrap();
    record.workspace_roots = vec![rb_schema::session::WorkspaceRoot {
        path: outside.path().to_string_lossy().to_string(),
        access: rb_schema::session::RootAccess::Read,
    }];
    s.app.store().save(&record).await.unwrap();

    daemon_turn(&s, "resume it").await;
    for call in ["call-resume", "call-resume-2"] {
        let (output, is_error) = s.result_of(call).await;
        assert!(!is_error, "{output}");
    }
    // The resumed run's read of the old root's file is out of the
    // workspace: the parent grants no such root now.
    let read = requests_of(&requests, "scout")
        .iter()
        .rev()
        .find_map(|request| result_in(request, "call-read"))
        .expect("the read's result");
    assert!(read.1, "the read is refused: {read:?}");
    assert!(read.0.contains("outside the workspace"), "{}", read.0);

    // A later resume does not resurrect the old root either: the child's
    // saved record still lists it, and it is still not authority.
    daemon_turn(&s, "once more").await;
    let again = requests_of(&requests, "scout")
        .iter()
        .rev()
        .find_map(|request| result_in(request, "call-read-2"))
        .expect("the second read's result");
    assert!(again.1, "the second read is refused: {again:?}");
    assert!(again.0.contains("outside the workspace"), "{}", again.0);
}
/// Aliases repeat across daemon lifetimes, so a parent can hold more than
/// one saved child under the alias a resume names. That is refused with
/// both children named, not quietly resolved to whichever the disk offered
/// first: resume by the child's session id instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alias_of_two_saved_children_is_refused_with_both_named() {
    let dir = scratch_dir();
    let first = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&first).await;
    let parent_id = parent_ready_to_spawn(&first, "explore-test").await;
    let spawn = |title: &'static str| {
        let app = first.clone();
        let parent = parent_id.clone();
        async move {
            app.spawn_child(SpawnRequest {
                write_refusals: Default::default(),
                parent_session_id: parent,
                agent: "explore-test".into(),
                task: "look".into(),
                cwd: scratch_dir(),
                title: Some(title.into()),
                mode_override: Some("dangerous".into()),
                provider_override: None,
                model_override: None,
                effort: None,
                surface: rb_agent::agents::SpawnSurface::Inline,
                workspace_roots: Vec::new(),
                parent_tool_use_id: None,
                output_schema: None,
                isolation: None,
            })
            .await
            .expect("spawn_child")
            .child_session_id
        }
    };
    let one = spawn("First look").await;
    let two = spawn("Second look").await;
    // The second child's saved alias becomes the first's, as two daemon
    // lifetimes each naming a child the same way leave on disk.
    let mut record = first.store().load(&two).await.unwrap();
    record.spawn.as_mut().expect("spawn facts").alias = "first-look".into();
    first.store().save(&record).await.unwrap();
    restart_daemon(first).await;

    let second = Arc::new(
        build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).expect("build_engine"),
    );
    install_echo_provider(&second).await;
    restarted_side(&second, &parent_id, Some("explore-test")).await;
    let parent = second.top_level_spawn_context(&parent_id).await.unwrap();
    let error = second
        .clone()
        .resume_foreground(
            &parent,
            &resume_ask("first-look", "one more"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("the alias names two children");
    assert!(
        error
            .to_string()
            .contains("names more than one saved child")
            && error.to_string().contains(&one)
            && error.to_string().contains(&two),
        "{error:#}"
    );
}

/// A child under a `dangerous` parent that asks for `auto` does not get it
/// while auto's reviewer is unnamed: it runs in `regular`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_asking_for_auto_without_a_reviewer_runs_in_regular() {
    let backend = Arc::new(RecordingBackend::default());
    let config = fake_config();
    let app = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .spawn_backend(backend.clone())
            .build()
            .expect("build"),
    );
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-spawn",
            "spawn",
            json!({ "background": false, "task": "do it", "mode": "auto" }),
        )]),
        _ => text("done"),
    });
    app.set_provider_for_test(provider).await;
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = session.id.clone();
    app.insert_session_for_test(session).await;
    // A runtime with no config: auto has no reviewer.
    install_test_runtime(&app, &id).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.engine.reviewer_missing("auto").is_empty());
    runtime.set_mode("dangerous".into()).await;
    app.insert_bus_for_test(&id, Arc::new(SessionBus::new(&id)))
        .await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.clone()
        .send_message(
            &id,
            vec![ContentBlock::Text { text: "go".into() }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("send_message");
    let plans = backend.plans.lock().unwrap().clone();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].agent.name, "general");
    assert_eq!(plans[0].mode, "regular");
}
