//! The session VM's actor through the engine: real sessions and children
//! whose hooks wait, and a VM the watchdog declares dead (plugins 8).

use super::*;
use crate::testing::{FnProvider, TestSession, fake_config_in, test_session, text, tool_calls};
use rb_agent::agents::{
    AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
    SpawnAllowList, SpawnCapability, ToolCapability,
};
use rb_providers::ProviderRequest;
use serde_json::json;

/// How many messages are not notes: a session's first turn carries the
/// runtime's skills note.
fn not_notes(messages: &[TranscriptMessage]) -> usize {
    messages.iter().filter(|m| m.role != Role::Note).count()
}

/// An engine over a config of its own, whose `init.lua` is `init`, answering
/// every request with "ok" unless a test gives it a provider.
/// Fields drop in order: the engine and what it runs go before its data
/// dir, or a write it still makes races the removal and leaves the dir.
struct Fixture {
    app: Arc<Engine>,
    project: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(init: &str) -> Self {
        let (provider, _) = FnProvider::new(|_, _| text("ok"));
        Self::with(init, provider).await
    }

    async fn with(init: &str, provider: Arc<FnProvider>) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = fake_config_in(tmp.path(), &["anthropic"]);
        let path = tmp.path().join("init.lua");
        let mut source = std::fs::read_to_string(&path).expect("init.lua");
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

    async fn open(&self) -> String {
        let (provider, model) = self.app.default_selection().await;
        self.app
            .open_session(
                None,
                provider,
                model,
                self.project.to_string_lossy().to_string(),
            )
            .await
            .expect("open_session")
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                _ => None,
            })
            .expect("SessionOpened")
    }
}

/// Run a user turn and return its events.
async fn send(app: Arc<Engine>, session_id: String, message: &str) -> Vec<ServerEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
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
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// A hook in one session that waits on a timer holds up neither that
/// session's VM nor the daemon: another session's turn runs to its end on
/// the one worker thread meanwhile. The wait is longer than a handler's CPU
/// budget, which a wait does not spend.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_hook_that_waits_on_a_timer_does_not_block_another_sessions_turn() {
    // The slow hook waits past the budget and then on a gate the test opens
    // only after the fast turn has ended, so a fast turn held up behind it
    // hangs.
    let scratch = rb_testing::TestDir::new();
    let (started, gate) = (scratch.join("started"), scratch.join("gate"));
    let fx = Fixture::new(&format!(
        r#"
        {gated}
        rb.on("prompt.submit", function(ctx)
          if ctx.text == "slow" then gated(2500) end
        end)
        "#,
        gated = super::gated_lua(&started, &gate),
    ))
    .await;
    let (a, b) = (fx.open().await, fx.open().await);
    let slow = tokio::spawn(send(fx.app.clone(), a.clone(), "slow"));
    crate::testing::wait_for_file(&started).await;
    tokio::time::timeout(
        rb_testing::HANG_LIMIT,
        send(fx.app.clone(), b.clone(), "fast"),
    )
    .await
    .expect("the second session waited for the first one's hook");
    assert!(!slow.is_finished(), "the hook did not wait");
    std::fs::write(&gate, "").expect("open the gate");
    slow.await.expect("the slow turn");
    for id in [&a, &b] {
        let session = fx.app.get_session(id).await.expect("session");
        let messages = &session.lock().await.messages;
        assert_eq!(not_notes(messages), 2, "{id}: the turn was answered");
    }
}

fn worker(name: &str) -> AgentDefinition {
    AgentDefinition {
        name: name.to_string(),
        label: name.to_string(),
        description: format!("the {name} agent"),
        prompt: AgentPrompt::Text {
            text: format!("[agent {name}]"),
        },
        model: AgentModelDefaults::default(),
        tools: ToolCapability::Named {
            names: vec!["read_file".to_string()],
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
    }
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

/// Two children spawned in one reply run at once and share their parent's
/// VM. Their `tool.call` hooks interleave at their waits, and each sees its
/// own session in `rb.session.id()` before and after every wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_children_in_parallel_see_their_own_session_in_their_hooks() {
    let (provider, _) = FnProvider::new(|_, request| {
        let answered = request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        match (agent_of(request).as_str(), answered) {
            ("lead", false) => tool_calls(&[
                (
                    "call-a",
                    "spawn",
                    json!({ "agent": "one", "background": false, "task": "read" }),
                ),
                (
                    "call-b",
                    "spawn",
                    json!({ "agent": "two", "background": false, "task": "read" }),
                ),
            ]),
            ("one", false) => tool_calls(&[("read-a", "read_file", json!({ "path": "note.txt" }))]),
            ("two", false) => tool_calls(&[("read-b", "read_file", json!({ "path": "note.txt" }))]),
            _ => text("done"),
        }
    });
    let s: TestSession = test_session(
        fake_config(),
        provider,
        "regular",
        r#"
        inflight, most = 0, 0
        rb.on("tool.call", function(ctx)
          if ctx.tool ~= "read_file" then return end
          inflight = inflight + 1
          if inflight > most then most = inflight end
          local seen = { rb.session.id() }
          for _ = 1, 4 do
            rb.async.sleep(60)
            table.insert(seen, rb.session.id())
          end
          inflight = inflight - 1
          log("seen " .. ctx.session_id .. " " .. table.concat(seen, " ") .. " most " .. most)
        end)
        "#,
    )
    .await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("note");
    for name in ["one", "two"] {
        let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
        runtime
            .host
            .agents_registry()
            .lock()
            .unwrap()
            .register_agent(worker(name))
            .unwrap();
    }

    s.send("go", CancellationToken::new()).await;

    let seen: Vec<Vec<String>> = s
        .hook_lines()
        .into_iter()
        .filter_map(|line| line.strip_prefix("seen ").map(str::to_string))
        .map(|line| line.split(' ').map(str::to_string).collect())
        .collect();
    assert_eq!(seen.len(), 2, "one read per child: {seen:?}");
    let mut sessions = Vec::new();
    for line in &seen {
        let (session, rest) = line.split_first().unwrap();
        assert_ne!(session, &s.id, "a child's hook, not the lead's");
        assert!(
            rest[..5].iter().all(|id| id == session),
            "a hook saw another session: {line:?}"
        );
        sessions.push(session.clone());
    }
    assert_ne!(sessions[0], sessions[1]);
    assert_eq!(
        seen.iter().map(|line| line[7].as_str()).max(),
        Some("2"),
        "the two hooks ran at once: {seen:?}"
    );
}

/// A handler that never comes back from a Rust function is past the
/// deadline. The watchdog declares the session's VM dead, the turn goes on
/// without the handler, and the session gets a fresh VM from its config,
/// whose handlers run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_session_vm_is_replaced_with_a_fresh_one() {
    let fx = Fixture::new(
        r#"
        rb.on("prompt.submit", function(ctx)
          if ctx.text == "hang" then __block_ms(3500) end
          if ctx.text == "blocked" then return { block = "the fresh VM answers" } end
        end, { timeout_ms = 200 })
        "#,
    )
    .await;
    let id = fx.open().await;
    let bus = fx.app.get_bus(&id).await.expect("bus");
    let (writer, mut notices) = tokio::sync::mpsc::unbounded_channel();
    let _attached = bus.attach(writer);
    let before = fx.app.get_runtime(&id).await.expect("runtime");

    // The handler times out at 200 ms and fails open: the turn is answered.
    send(fx.app.clone(), id.clone(), "hang").await;
    assert_eq!(
        not_notes(&fx.app.get_session(&id).await.unwrap().lock().await.messages),
        2
    );

    // 200 ms of budget and 2 s of grace later, the VM is dead and replaced.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = fx.app.get_runtime(&id).await.expect("runtime");
        if !Arc::ptr_eq(&now, &before) {
            assert!(!now.host.is_dead());
            break;
        }
        assert!(Instant::now() < deadline, "the dead VM was never replaced");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(before.host.is_dead());
    drop(before);
    // The notice follows the swap: the engine sends it once the fresh VM
    // stands, so it may still be on its way here.
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(message) = notices.recv().await {
            if format!("{message:?}").contains("stopped responding while running hook") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(told, "the session was not told");

    // The fresh VM runs the config's handlers.
    let events = send(fx.app.clone(), id.clone(), "blocked").await;
    assert!(
        events
            .iter()
            .any(|event| format!("{event:?}").contains("the fresh VM answers")),
        "{events:?}"
    );
}

/// The output of the tool result for `tool_use_id` in session `id`.
async fn result_of(app: &Engine, id: &str, tool_use_id: &str) -> String {
    let session = app.get_session(id).await.expect("session");
    let session = session.lock().await;
    session
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id: found,
                output,
                ..
            } if found == tool_use_id => Some(output.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {tool_use_id}"))
}

/// Regression: Ctrl-C did not reach a Lua hook in flight. The turn's scope
/// ended only after `turn.complete`, so a `tool.call` hook that waited held
/// the cancelled turn for as long as it waited. It holds here in the step a
/// `turn.complete` hook continued, which once ran outside the turn's scope
/// altogether.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_reaches_a_hook_that_waits_in_a_continued_turn() {
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => text("first"),
        1 => tool_calls(&[("wait", "read_file", json!({ "path": "note.txt" }))]),
        _ => text("done"),
    });
    let s: TestSession = test_session(
        fake_config(),
        provider,
        "regular",
        r#"
        local continued = false
        rb.on("turn.complete", function(ctx)
          if not continued then
            continued = true
            return { continue = "check your work" }
          end
        end)
        rb.on("tool.call", function(ctx)
          if ctx.tool_use_id ~= "wait" then return end
          local ok, err = pcall(rb.async.sleep, 50000)
          log("waited " .. tostring(err))
        end, { timeout_ms = 60000 })
        "#,
    )
    .await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("note");
    let cancel = CancellationToken::new();
    let turn = tokio::spawn({
        let (app, id, cancel) = (s.app.clone(), s.id.clone(), cancel.clone());
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.send_message(
                &id,
                vec![ContentBlock::Text {
                    text: "go".to_string(),
                }],
                tx,
                cancel,
            )
            .await
        }
    });
    // Wait until the hook waits, in the continued step.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !s
        .hook_lines()
        .iter()
        .any(|line| line == "tool.call read_file wait")
    {
        assert!(Instant::now() < deadline, "the hook never ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    tokio::time::timeout(rb_testing::HANG_LIMIT, turn)
        .await
        .expect("the cancelled turn ended")
        .expect("the turn task")
        .expect("send_message");
    assert!(
        s.hook_lines()
            .iter()
            .any(|line| line == "waited rb.Cancelled"),
        "{:?}",
        s.hook_lines()
    );
    // Only the hook in flight heard the cancel: the turn's own end still ran.
    assert_eq!(
        s.hook_lines().last().map(String::as_str),
        Some("turn.complete cancelled")
    );
}

/// Regression: the turn that was running when its session's VM died kept
/// the dead VM's hooks until it ended, so every later hook of that turn
/// failed, and a guard denied every call. The dead host hands over to the
/// fresh one: only the hook that hung fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_whose_vm_died_runs_its_later_hooks_on_the_fresh_vm() {
    let replaced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (provider, _) = FnProvider::new({
        let replaced = replaced.clone();
        move |n, _| match n {
            0 => tool_calls(&[("hang", "read_file", json!({ "path": "note.txt" }))]),
            1 => {
                // The model takes its time: the VM dies and is replaced
                // before it calls the next tool.
                let deadline = Instant::now() + Duration::from_secs(15);
                while !replaced.load(std::sync::atomic::Ordering::SeqCst) {
                    assert!(Instant::now() < deadline, "the VM was never replaced");
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "ratchet: a test sleeps instead of waiting on a signal"
                    )]
                    std::thread::sleep(Duration::from_millis(20));
                }
                tool_calls(&[("later", "read_file", json!({ "path": "note.txt" }))])
            }
            _ => text("done"),
        }
    });
    let fx = Fixture::with(
        r#"
        rb.on("tool.call", function(ctx)
          if ctx.tool_use_id == "hang" then __block_ms(3500) end
          if ctx.tool_use_id == "later" then return { deny = "the fresh VM answered" } end
        end, { guard = true, timeout_ms = 200 })
        "#,
        provider,
    )
    .await;
    let id = fx.open().await;
    std::fs::write(fx.project.join("note.txt"), "hello").expect("note");
    let before = fx.app.get_runtime(&id).await.expect("runtime");
    let turn = tokio::spawn(send(fx.app.clone(), id.clone(), "go"));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = fx.app.get_runtime(&id).await.expect("runtime");
        if !Arc::ptr_eq(&now, &before) {
            break;
        }
        assert!(Instant::now() < deadline, "the dead VM was never replaced");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(before.host.is_dead());
    drop(before);
    replaced.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ended")
        .expect("the turn task");
    // The hook that hung failed closed. The one after it ran on the fresh VM.
    let hang = result_of(&fx.app, &id, "hang").await;
    assert!(hang.contains("guard hook"), "{hang}");
    let later = result_of(&fx.app, &id, "later").await;
    assert!(later.contains("the fresh VM answered"), "{later}");
}

/// Closing a session ends its VM thread and lets go of what the VM holds.
/// The thread keeps a handle on the VM, and the VM's bindings keep the
/// session store, so the store's handle count falls back to what it was
/// before the session opened only once the thread is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_session_ends_its_vm_thread_and_releases_the_store() {
    let fixture = Fixture::new("").await;
    let store = fixture.app.store();
    let before = Arc::strong_count(&store);
    let id = fixture.open().await;
    // A turn runs hooks on the actor, so its thread is started.
    send(fixture.app.clone(), id.clone(), "hi").await;
    let runtime = {
        let runtime = fixture.app.get_runtime(&id).await.expect("runtime");
        Arc::downgrade(&runtime)
    };
    assert!(
        Arc::strong_count(&store) > before,
        "the open session's VM holds the store"
    );

    fixture.app.close_session(&id).await.expect("close");

    wait_until("the closed session's runtime is freed", || {
        runtime.strong_count() == 0
    })
    .await;
    wait_until("the closed session's VM lets go of the store", || {
        Arc::strong_count(&store) == before
    })
    .await;
}

/// Wait for a state of the daemon that has no event to wait on.
async fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never happened"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}
