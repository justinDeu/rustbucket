//! The session VM's actor seen through the host: hooks that wait, hooks of
//! children that interleave, a hook that fires a hook, the deadline and the
//! watchdog (plugins 8).

use super::LuaHost;
use rb_agent::hooks::Hooks;
use rb_schema::hook::*;
use serde_json::json;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn host(init: &str) -> Arc<LuaHost> {
    let host = LuaHost::new().expect("host");
    host.load_bundled().expect("bundled plugins");
    run(&host, init);
    Arc::new(host)
}

fn run(host: &LuaHost, init: &str) {
    host.set_hook_owner("user");
    host.run_user_init(std::path::Path::new("init.lua"), init)
        .expect("init runs");
}

fn call(session: &str, tool: &str, id: &str) -> ToolRunCtx {
    ToolRunCtx {
        call: ToolCallCtx {
            session_id: session.into(),
            turn_id: "t1".into(),
            tool: tool.into(),
            tool_use_id: id.into(),
            input: json!({}),
            cwd: "/work".into(),
            agent: None,
            mode: "regular".into(),
            category: "read".into(),
            resources: vec![],
            command: None,
            mcp: None,
        },
        approved: false,
    }
}

fn denial(verdict: ToolVerdict) -> String {
    match verdict {
        ToolVerdict::Deny { reason } => reason,
        other => panic!("expected a deny, got {other:?}"),
    }
}

/// Children share their parent's VM. Two of them fire hooks at once, and
/// every session-implicit call in each hook resolves to its own session,
/// before and after the waits that let the other run (plugins 8.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_children_firing_hooks_at_once_each_see_their_own_session() {
    let host = host(
        r#"
        inflight, most = 0, 0
        rb.on("tool.call", function(ctx)
          inflight = inflight + 1
          if inflight > most then most = inflight end
          local seen = { rb.session.id() }
          for i = 1, 5 do
            rb.async.sleep(10 + (#ctx.session_id * i) % 7)
            table.insert(seen, rb.session.id())
          end
          inflight = inflight - 1
          return { deny = ctx.session_id .. ":" .. table.concat(seen, ",") }
        end)
        "#,
    );
    let (first, second) = (
        call("child-a", "read_file", "c1"),
        call("child-rb", "read_file", "c2"),
    );
    let (a, b) = tokio::join!(host.tool_call(&first), host.tool_call(&second));
    assert_eq!(denial(a), format!("child-a:{}", ["child-a"; 6].join(",")));
    assert_eq!(denial(b), format!("child-rb:{}", ["child-rb"; 6].join(",")));
    let most: i64 = host.lua().globals().get("most").unwrap();
    assert_eq!(most, 2, "the two hooks ran at once");
}

/// A hook that waits holds up neither the VM nor the caller's thread: a
/// second hook runs to its end while the first sleeps, and the sleep spends
/// none of the 2 s budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_hook_that_waits_does_not_hold_up_the_next() {
    let host = host(
        r#"
        rb.on("tool.call", function(ctx)
          if ctx.tool == "slow" then rb.async.sleep(2300) end
          return { deny = ctx.tool }
        end)
        "#,
    );
    let started = Instant::now();
    let slow = tokio::spawn({
        let host = host.clone();
        async move { host.tool_call(&call("s", "slow", "c1")).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        denial(host.tool_call(&call("s", "fast", "c2")).await),
        "fast"
    );
    assert_eq!(denial(slow.await.unwrap()), "slow");
    assert!(started.elapsed() >= Duration::from_millis(2300));
}

/// Regression: a handler that made the host fire a hook of its own VM
/// deadlocked on the hook lock, which the outer handler held. The inner hook
/// now runs as another coroutine while the outer one waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_fires_a_hook_of_its_own_vm_does_not_deadlock() {
    let host = host("");
    let weak: Weak<LuaHost> = Arc::downgrade(&host);
    let fire = rb_lua::actor::waiting_function(host.lua(), "fire_result", move |_, ()| {
        let host = weak.upgrade();
        Ok(async move {
            let host = host.ok_or("the host is gone")?;
            let patch = host
                .tool_result(&ToolResultCtx {
                    call: call("s", "read_file", "inner").call,
                    output: "out".into(),
                    is_error: false,
                    duration_ms: 1,
                    truncated: false,
                    modified_by: vec![],
                })
                .await;
            Ok::<_, String>(patch.append.unwrap_or_default())
        })
    })
    .unwrap();
    host.lua().globals().set("fire_result", fire).unwrap();
    run(
        &host,
        r#"
        rb.on("tool.result", function(ctx) return { append = "inner ran" } end)
        rb.on("tool.call", function(ctx) return { deny = "inner said " .. fire_result() } end)
        "#,
    );
    let verdict = tokio::time::timeout(
        Duration::from_secs(10),
        host.tool_call(&call("s", "read_file", "outer")),
    )
    .await
    .expect("no deadlock");
    assert_eq!(denial(verdict), "inner said [user] inner ran");
}

/// A handler that never returns from a Rust function is out of the
/// deadline's reach. The watchdog declares the VM dead: the pending hook
/// fails by its policy, a guard closed and an ordinary one open, the owner
/// hears which hook hung, and later hooks fail at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watchdog_stops_a_stuck_hook_and_the_vm_fails_by_policy() {
    let host = LuaHost::with_watchdog_grace(Duration::from_millis(100))
        .expect("host")
        .with_hook_budget(Duration::from_millis(50));
    host.load_bundled().expect("bundled plugins");
    run(
        &host,
        r#"
        rb.on("tool.call", function(ctx) __block_ms(30000) end, { guard = true, id = "stuck" })
        rb.on("tool.result", function(ctx) return { append = "never" } end)
        "#,
    );
    let heard = Arc::new(std::sync::Mutex::new(None));
    {
        let heard = heard.clone();
        host.on_dead(move |death| *heard.lock().unwrap() = Some(death.label.clone()));
    }
    let reason = denial(host.tool_call(&call("s", "shell", "c1")).await);
    assert!(
        reason.contains("stopped responding while running hook stuck (tool.call)"),
        "{reason}"
    );
    assert!(host.is_dead());
    assert_eq!(
        heard.lock().unwrap().as_deref(),
        Some("hook stuck (tool.call)")
    );
    // An ordinary hook of the dead VM fails open, at once.
    let patch = host
        .tool_result(&ToolResultCtx {
            call: call("s", "shell", "c1").call,
            output: "out".into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        })
        .await;
    assert_eq!(patch.append, None);
    // Dropping the host does not wait for the stuck thread.
    drop(host);
}

/// A runaway loop is the deadline's: the hook fails within its budget and
/// the VM goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runaway_hook_is_stopped_by_the_deadline_and_the_vm_goes_on() {
    let host = LuaHost::new()
        .expect("host")
        .with_hook_budget(Duration::from_millis(50));
    host.load_bundled().expect("bundled plugins");
    run(
        &host,
        r#"
        rb.on("tool.call", function(ctx)
          if ctx.tool == "spin" then while true do end end
          return { deny = "fine" }
        end, { guard = true })
        "#,
    );
    let reason = denial(host.tool_call(&call("s", "spin", "c1")).await);
    assert!(reason.contains("hook budget exceeded"), "{reason}");
    assert_eq!(denial(host.tool_call(&call("s", "x", "c2")).await), "fine");
    assert!(!host.is_dead());
}

/// Waiting is for callbacks: `init.lua` cannot, and neither can a coroutine
/// the script made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_is_refused_while_loading_and_in_a_scripts_own_coroutine() {
    let host = LuaHost::new().expect("host");
    host.load_bundled().expect("bundled plugins");
    let error = host
        .run_user_init(std::path::Path::new("init.lua"), "rb.async.sleep(1)")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rb.async.sleep: runs in a callback, not while the files load"),
        "{error}"
    );
    run(
        &host,
        r#"
        rb.on("tool.call", function(ctx)
          local co = coroutine.create(function() rb.async.sleep(1) end)
          local ok, err = coroutine.resume(co)
          return { deny = tostring(err) }
        end)
        "#,
    );
    let reason = denial(host.tool_call(&call("s", "x", "c1")).await);
    assert!(
        reason.contains("cannot wait here: use rb.async.run"),
        "{reason}"
    );
}

/// A hook's `timeout_ms` is a wall clock now: past it the hook is cancelled,
/// its wait raises `rb.Cancelled`, and the call goes on without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_past_its_timeout_is_cancelled() {
    let host = host(
        r#"
        rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.async.sleep, 60000)
          cancelled = (err == rb.Cancelled)
          return { deny = "too late" }
        end, { timeout_ms = 100 })
        "#,
    );
    let verdict = host.tool_call(&call("s", "x", "c1")).await;
    assert_eq!(verdict, ToolVerdict::Proceed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while host
        .lua()
        .globals()
        .get::<Option<bool>>("cancelled")
        .unwrap()
        != Some(true)
    {
        assert!(Instant::now() < deadline, "the hook never saw rb.Cancelled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The end of a turn cancels the hooks still running in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_turn_cancels_its_hooks() {
    let host = host(
        r#"
        rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.async.sleep, 60000)
          return { deny = tostring(err) }
        end)
        "#,
    );
    host.turn_opened("s", &CancellationToken::new());
    let pending = tokio::spawn({
        let host = host.clone();
        async move { host.tool_call(&call("s", "x", "c1")).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    host.turn_closed("s");
    assert_eq!(denial(pending.await.unwrap()), "rb.Cancelled");
}

/// Regression: Ctrl-C did not reach a hook in flight. The turn's scope
/// ended only after its `turn.complete` handlers, so a `tool.call` hook that
/// waited held the cancelled turn for as long as its wait. The turn's cancel
/// token now ends its scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_turn_reaches_a_hook_in_flight() {
    // The hook tells the test it is running before it sleeps: the cancel is
    // sent once the hook is in flight, not after a guessed delay, which a
    // loaded machine could outlast and cancel a hook that never started.
    let entered = super::test_bindings::open_gate("hook-in-flight");
    let host = host(
        r#"
        rb.on("tool.call", function(ctx)
          __signal_gate("hook-in-flight")
          local ok, err = pcall(rb.async.sleep, 50000)
          return { deny = tostring(err) }
        end, { timeout_ms = 60000 })
        "#,
    );
    let cancel = CancellationToken::new();
    host.turn_opened("s", &cancel);
    let pending = tokio::spawn({
        let host = host.clone();
        async move { host.tool_call(&call("s", "x", "c1")).await }
    });
    tokio::task::spawn_blocking(move || entered.recv().expect("the hook ran"))
        .await
        .unwrap();
    cancel.cancel();
    let verdict = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .expect("the hook heard the cancel")
        .unwrap();
    assert_eq!(denial(verdict), "rb.Cancelled");
    host.turn_closed("s");
}

/// Regression: a host dropped while one of its hooks was stuck in a C
/// function, before the watchdog gave up on it, freed its VM on the
/// dropping thread, which waited for the stuck call to return. On an async
/// thread that held up the daemon (`/reload` dropped it under the runtime
/// registry's lock). The host is freed on a thread of its own now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_host_with_a_hook_stuck_in_c_does_not_wait_for_it() {
    // The hook holds the actor's thread in Rust on a gate the test opens
    // after the drop. The watchdog waits longer than the backstop, so the
    // host is still alive, not dead, when it is dropped.
    let entered = super::test_bindings::open_gate("stuck-in-c-at-drop");
    let host = LuaHost::with_watchdog_grace(rb_testing::HANG_LIMIT)
        .expect("host")
        .with_hook_budget(Duration::from_millis(50));
    host.load_bundled().expect("bundled plugins");
    run(
        &host,
        r#"
        rb.on("tool.call", function(ctx) __wait_gate("stuck-in-c-at-drop") end, { timeout_ms = 100 })
        "#,
    );
    let host = Arc::new(host);
    let weak = host.lua().weak();
    // The hook times out and the call goes on, while the actor's thread is
    // still in the Rust function, inside the watchdog's grace.
    assert_eq!(
        host.tool_call(&call("s", "x", "c1")).await,
        ToolVerdict::Proceed
    );
    assert!(!host.is_dead());
    // Open the gate on every way out of the test, so a failure below cannot
    // leave the hook, or a drop waiting on it, stuck for good.
    struct OpenOnExit;
    impl Drop for OpenOnExit {
        fn drop(&mut self) {
            super::test_bindings::release_gate("stuck-in-c-at-drop");
        }
    }
    let open_on_exit = OpenOnExit;
    entered
        .recv_timeout(rb_testing::HANG_LIMIT)
        .expect("the hook reached the gate");
    // The gate stays shut until the drop returns, so a drop that waited for
    // the stuck call does not return. It runs on a thread that nothing
    // joins, so the test fails at the backstop instead of hanging.
    let (dropped, done) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        // Dropped in the runtime's context, as an async thread drops it.
        let _context = runtime.enter();
        drop(host);
        let _ = dropped.send(());
    });
    tokio::task::spawn_blocking(move || done.recv_timeout(rb_testing::HANG_LIMIT))
        .await
        .expect("join")
        .expect("the drop waited for the stuck call");
    assert!(
        weak.try_upgrade().is_some(),
        "the VM went with the call stuck"
    );
    drop(open_on_exit);
    // The VM goes once the call returns.
    let deadline = Instant::now() + rb_testing::HANG_LIMIT;
    while weak.try_upgrade().is_some() {
        assert!(Instant::now() < deadline, "the VM was not freed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Dropping the host ends its actor thread and frees the VM, even with a
/// hook parked in a wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_host_ends_the_actor_and_frees_the_vm() {
    let host = host(
        r#"
        rb.on("tool.call", function(ctx) rb.async.sleep(60000) end)
        "#,
    );
    let weak = host.lua().weak();
    let pending = tokio::spawn({
        let host = host.clone();
        async move { host.tool_call(&call("s", "x", "c1")).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The spawned call holds the last handle once this one goes.
    drop(host);
    pending.abort();
    let _ = pending.await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while weak.try_upgrade().is_some() {
        assert!(Instant::now() < deadline, "the VM was not freed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn helper_spec() -> rb_tools::exec::ProcessSpec {
    rb_tools::exec::ProcessSpec::new(
        "true",
        std::path::PathBuf::from("/"),
        rb_tools::exec::ExecPurpose::Helper,
    )
}

/// A function wrapper runs in the VM, so a thread that is not the VM's
/// waited for its lock for as long as a callback stuck in a C function held
/// it. Daemon workers starting a shell call or a job would all pile up there.
/// The wait is bounded now and the process does not start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exec_wrapper_does_not_pin_a_thread_while_the_vm_is_stuck_in_c() {
    // The watchdog waits longer than the hook blocks, so the VM is stuck,
    // not dead, when the wrapper runs, however slow the machine.
    let host = LuaHost::with_watchdog_grace(rb_testing::HANG_LIMIT)
        .expect("host")
        .with_hook_budget(Duration::from_millis(50));
    host.load_bundled().expect("bundled plugins");
    run(
        &host,
        r#"
        rb.exec.register_wrapper("sandbox", function(spec) return spec end)
        rb.on("tool.call", function(ctx) __block_ms(10000) end, { timeout_ms = 100 })
        "#,
    );
    let host = Arc::new(host);
    // The hook times out and the call goes on, while the actor's thread is
    // still in the Rust function, inside the watchdog's grace.
    assert_eq!(
        host.tool_call(&call("s", "x", "c1")).await,
        ToolVerdict::Proceed
    );
    assert!(!host.is_dead());
    let wrapper = host.exec_wrapper();
    let outcome = tokio::task::spawn_blocking(move || wrapper.wrap(helper_spec()))
        .await
        .expect("join");
    let error = outcome.expect_err("the wrapper could not run").to_string();
    assert!(error.contains("the exec wrapper sandbox failed"), "{error}");
}

/// A stdio MCP server's `Exec` outlives the VM it was made with. When that
/// VM dies and a fresh one takes its place, the server's relaunch goes
/// through the fresh VM's wrappers instead of failing until `/reload`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exec_wrapper_of_a_dead_vm_follows_its_successor() {
    const WRAP: &str = r#"
        rb.exec.register_wrapper("mark", function(spec)
          spec.env.WRAPPED_BY = "%"
          return spec
        end)
    "#;
    let dead = LuaHost::with_watchdog_grace(Duration::from_millis(100))
        .expect("host")
        .with_hook_budget(Duration::from_millis(50));
    dead.load_bundled().expect("bundled plugins");
    run(
        &dead,
        &format!(
            "{}\nrb.on(\"tool.call\", function(ctx) __block_ms(30000) end, {{ guard = true, id = \"stuck\" }})",
            WRAP.replace('%', "dead")
        ),
    );
    let fresh = Arc::new(LuaHost::new().expect("host"));
    run(&fresh, &WRAP.replace('%', "fresh"));
    // The exec of a session made before the VM died.
    let wrapper = dead.exec_wrapper();
    denial(dead.tool_call(&call("s", "shell", "c1")).await);
    assert!(dead.is_dead());
    let outcome = {
        let wrapper = wrapper.clone();
        tokio::task::spawn_blocking(move || wrapper.wrap(helper_spec()))
            .await
            .expect("join")
    };
    let error = outcome.expect_err("a dead VM runs no wrapper").to_string();
    assert!(error.contains("the Lua VM stopped responding"), "{error}");

    dead.hand_over(fresh);
    let spec = tokio::task::spawn_blocking(move || wrapper.wrap(helper_spec()))
        .await
        .expect("join")
        .expect("the fresh VM's wrapper runs");
    assert_eq!(
        spec.env.set.get(std::ffi::OsStr::new("WRAPPED_BY")),
        Some(&std::ffi::OsString::from("fresh"))
    );
}
