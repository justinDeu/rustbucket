use super::*;
use crate::attribution::Owner;
use std::sync::atomic::AtomicUsize;

const LONG: Duration = Duration::from_secs(10);

/// A VM with an actor, `sleep(ms)` as a waiting call, `session()` as a
/// session-implicit call, and `block(ms)`, a Rust function that holds the
/// thread the way a stuck C function does.
struct Rig {
    actor: Option<Actor>,
    lua: Lua,
}

impl Rig {
    fn new() -> Self {
        Self::with(ActorOptions::default())
    }

    fn with(options: ActorOptions) -> Self {
        let lua = Lua::new();
        let actor = Actor::new(&lua, options).expect("actor");
        let sleep = waiting_function(&lua, "sleep", |_, ms: u64| {
            Ok(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok::<_, String>(ms)
            })
        })
        .expect("sleep");
        lua.globals().set("sleep", sleep).unwrap();
        let fail = waiting_function(&lua, "fail", |_, text: String| {
            Ok(async move { Err::<(), _>(format!("fail: {text}")) })
        })
        .expect("fail");
        lua.globals().set("fail", fail).unwrap();
        lua.globals()
            .set(
                "session",
                lua.create_function(|lua, ()| Ok(current_session(lua)))
                    .unwrap(),
            )
            .unwrap();
        lua.globals()
            .set(
                "user_started",
                lua.create_function(|lua, ()| Ok(super::user_started(lua)))
                    .unwrap(),
            )
            .unwrap();
        lua.globals()
            .set(
                "block",
                lua.create_function(|_, ms: u64| {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "ratchet: a test sleeps instead of waiting on a signal"
                    )]
                    std::thread::sleep(Duration::from_millis(ms));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        Self {
            actor: Some(actor),
            lua,
        }
    }

    // declare() wakes pending calls before running the owner's handlers.
    // Receiving a call error alone cannot tell us the handler ran.
    fn death_notice(&self) -> impl std::future::Future<Output = Death> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        self.actor.as_ref().unwrap().on_dead(move |death| {
            let _ = tx.send(death.clone());
        });
        async move {
            tokio::time::timeout(LONG, rx.recv())
                .await
                .expect("no death notice")
                .expect("the actor dropped its handler")
        }
    }

    fn link(&self) -> ActorLink {
        self.actor.as_ref().expect("actor").link()
    }

    /// Call the global function `name` with `arg` as a callback of
    /// `session`, and take its first result as a string.
    fn call(
        &self,
        name: &str,
        arg: &str,
        session: &str,
        timeout: Duration,
    ) -> impl Future<Output = Result<String, CallError>> + Send + 'static + use<> {
        let link = self.link();
        let (name, arg) = (name.to_string(), arg.to_string());
        link.call(
            spec(&format!("{name}({arg})"), session, Duration::from_secs(2)),
            link.scopes().callback_token(Some(session), true),
            timeout,
            move |lua| {
                let function: Function = lua.globals().get(name.as_str())?;
                Ok((function, MultiValue::from_vec(vec![arg.into_lua(lua)?])))
            },
            |_, values| first(values).to_string(),
        )
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        drop(self.actor.take());
    }
}

use mlua::IntoLua;

fn spec(label: &str, session: &str, budget: Duration) -> Callback {
    Callback {
        label: label.to_string(),
        root: Root::new(Owner::User, label),
        session: Some(session.to_string()),
        user_started: false,
        budget,
        exceeded: "callback budget exceeded",
    }
}

/// A callback says whether the user started it, and a coroutine it creates
/// is the same callback. Loading and other threads are never user-started.
#[tokio::test]
async fn a_callback_knows_whether_the_user_started_it() {
    let rig = Rig::new();
    rig.lua
        .load("function ask() return tostring(user_started()) end")
        .exec()
        .unwrap();
    assert!(!super::user_started(&rig.lua), "no callback runs now");
    let run = |user_started: bool| {
        let link = rig.link();
        let mut spec = spec("ask", "s", Duration::from_secs(2));
        spec.user_started = user_started;
        link.call(
            spec,
            link.scopes().callback_token(Some("s"), true),
            Duration::from_secs(5),
            |lua| Ok((lua.globals().get("ask")?, MultiValue::new())),
            |_, values| first(values).to_string(),
        )
    };
    assert_eq!(run(false).await.unwrap(), "false");
    assert_eq!(run(true).await.unwrap(), "true");
}

/// A callback that waits lets the next one run: the second finishes first.
#[tokio::test]
async fn a_waiting_callback_does_not_hold_up_the_next() {
    let rig = Rig::new();
    rig.lua
        .load(
            r#"
            order = {}
            function slow(x) sleep(300); table.insert(order, x); return x end
            function fast(x) table.insert(order, x); return x end
        "#,
        )
        .exec()
        .unwrap();
    let slow = rig.call("slow", "slow", "a", LONG);
    let fast = rig.call("fast", "fast", "b", LONG);
    assert_eq!(fast.await.unwrap(), "fast");
    assert_eq!(slow.await.unwrap(), "slow");
    let order: Vec<String> = rig.lua.globals().get("order").unwrap();
    assert_eq!(order, ["fast", "slow"]);
}

/// Two sessions' callbacks interleave at their waits, and each sees its own
/// session before and after every wait (plugins 8.5).
#[tokio::test]
async fn interleaved_callbacks_keep_their_own_session() {
    let rig = Rig::new();
    rig.lua
        .load(
            r#"
            function track(steps)
              local seen = { session() }
              for i = 1, tonumber(steps) do
                sleep(i * 7 % 23)
                table.insert(seen, session())
              end
              return table.concat(seen, ",")
            end
        "#,
        )
        .exec()
        .unwrap();
    let a = rig.call("track", "6", "child-a", LONG);
    let b = rig.call("track", "6", "child-b", LONG);
    let (a, b) = tokio::join!(a, b);
    assert_eq!(a.unwrap(), ["child-a"; 7].join(","));
    assert_eq!(b.unwrap(), ["child-b"; 7].join(","));
}

#[tokio::test]
async fn callbacks_start_in_the_order_they_were_queued() {
    let rig = Rig::new();
    rig.lua
        .load("order = {} function note(x) table.insert(order, x) return x end")
        .exec()
        .unwrap();
    let calls: Vec<_> = (0..20)
        .map(|n| rig.call("note", &n.to_string(), "s", LONG))
        .collect();
    // Awaited backwards: the order is the order of the calls.
    for call in calls.into_iter().rev() {
        call.await.unwrap();
    }
    let order: Vec<String> = rig.lua.globals().get("order").unwrap();
    let expected: Vec<String> = (0..20).map(|n| n.to_string()).collect();
    assert_eq!(order, expected);
}

#[tokio::test]
async fn an_operation_error_is_a_lua_error_the_callback_can_catch() {
    let rig = Rig::new();
    rig.lua
        .load(
            r#"
            function caught(x) local ok, err = pcall(fail, x) return tostring(ok) .. " " .. err end
            function raised(x) fail(x) end
        "#,
        )
        .exec()
        .unwrap();
    assert_eq!(
        rig.call("caught", "boom", "s", LONG).await.unwrap(),
        "false fail: boom"
    );
    let error = rig.call("raised", "boom", "s", LONG).await.unwrap_err();
    assert!(error.to_string().contains("fail: boom"), "{error}");
}

#[tokio::test]
async fn waiting_is_refused_outside_a_host_callback() {
    let rig = Rig::new();
    // Sync context: called straight from Rust.
    let error = rig.lua.load("sleep(1)").exec().unwrap_err();
    assert!(
        error.to_string().contains("sleep: cannot wait here"),
        "{error}"
    );
    // Load.
    let shared = Shared::of(&rig.lua).unwrap();
    {
        let _loading = shared.loading();
        let error = rig.lua.load("sleep(1)").exec().unwrap_err();
        assert!(
            error.to_string().contains("sleep: runs in a callback"),
            "{error}"
        );
    }
    // A coroutine the script made inside a callback.
    rig.lua
        .load(
            r#"
            function nested()
              local ok, err = coroutine.resume(coroutine.create(function() sleep(1) end))
              return err
            end
        "#,
        )
        .exec()
        .unwrap();
    let error = rig.call("nested", "", "s", LONG).await.unwrap();
    assert!(
        error.contains("sleep: cannot wait here: use rb.async.run"),
        "{error}"
    );
}

#[tokio::test]
async fn a_yield_outside_a_waiting_call_fails_the_callback() {
    let rig = Rig::new();
    rig.lua
        .load("function yielder() coroutine.yield('x') end")
        .exec()
        .unwrap();
    let error = rig.call("yielder", "", "s", LONG).await.unwrap_err();
    assert!(
        error.to_string().contains("only inside a waiting call"),
        "{error}"
    );
}

/// A callback past its wall timeout is cancelled: its wait raises
/// `rb.Cancelled`, which it may catch, and it can wait no more.
#[tokio::test]
async fn a_timeout_cancels_the_wait_with_rb_cancelled() {
    let rig = Rig::new();
    rig.lua
        .load(
            r#"
            function stubborn()
              local ok, err = pcall(sleep, 60000)
              seen = (err == rb.Cancelled) and tostring(err) or tostring(err)
              local again, err2 = pcall(sleep, 1)
              seen_again = (err2 == rb.Cancelled)
              return "done"
            end
        "#,
        )
        .exec()
        .unwrap();
    let error = rig
        .call("stubborn", "", "s", Duration::from_millis(100))
        .await
        .unwrap_err();
    assert_eq!(error, CallError::Timeout(Duration::from_millis(100)));
    let deadline = Instant::now() + LONG;
    while rig.lua.globals().get::<Option<bool>>("seen_again").unwrap() != Some(true) {
        assert!(
            Instant::now() < deadline,
            "the callback was never cancelled"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        rig.lua.globals().get::<String>("seen").unwrap(),
        "rb.Cancelled"
    );
}

#[tokio::test]
async fn ending_a_turn_cancels_its_callbacks() {
    let rig = Rig::new();
    rig.lua
        .load("function wait_long() sleep(60000) return 'woke' end")
        .exec()
        .unwrap();
    rig.link()
        .scopes()
        .begin_turn("s", &CancellationToken::new());
    let call = rig.call("wait_long", "", "s", LONG);
    let link = rig.link();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        link.scopes().end_turn("s");
    });
    assert_eq!(call.await.unwrap_err(), CallError::Cancelled);
}

#[tokio::test]
async fn a_runaway_loop_is_stopped_by_the_deadline() {
    let rig = Rig::new();
    rig.lua
        .load("function spin() while true do end end")
        .exec()
        .unwrap();
    let link = rig.link();
    let call = link.call(
        spec("spin", "s", Duration::from_millis(50)),
        CancellationToken::new(),
        LONG,
        |lua| Ok((lua.globals().get("spin")?, MultiValue::new())),
        |_, _| Ok(()),
    );
    let error = call.await.unwrap_err();
    assert!(
        error.to_string().contains("callback budget exceeded"),
        "{error}"
    );
    // The actor goes on.
    rig.lua
        .load("function ok() return 'ok' end")
        .exec()
        .unwrap();
    assert_eq!(rig.call("ok", "", "s", LONG).await.unwrap(), "ok");
}

/// A callback that waits spends no budget: three waits of 100 ms pass a
/// 50 ms budget.
#[tokio::test]
async fn a_waiting_callback_spends_no_budget() {
    let rig = Rig::new();
    rig.lua
        .load("function patient() sleep(100) sleep(100) sleep(100) return 'ok' end")
        .exec()
        .unwrap();
    let link = rig.link();
    let call = link.call(
        spec("patient", "s", Duration::from_millis(50)),
        CancellationToken::new(),
        LONG,
        |lua| Ok((lua.globals().get("patient")?, MultiValue::new())),
        |_, values| first(values).to_string(),
    );
    assert_eq!(call.await.unwrap(), "ok");
}

/// A Rust function that holds the thread is past the deadline's reach. The
/// watchdog declares the VM dead, the call fails at once, the owner hears of
/// it, and the thread ends on its own once the function returns.
#[tokio::test]
async fn the_watchdog_declares_a_stuck_vm_dead_and_lets_the_thread_go() {
    let rig = Rig::with(ActorOptions {
        name: "rb-lua-test".to_string(),
        grace: Duration::from_millis(100),
    });
    let notice = rig.death_notice();
    rig.lua
        .load("function stuck() block(1500) end")
        .exec()
        .unwrap();
    let link = rig.link();
    let health = link.health();
    assert!(!health.is_stuck());
    let call = link.call(
        spec("stuck", "s", Duration::from_millis(50)),
        CancellationToken::new(),
        LONG,
        |lua| Ok((lua.globals().get("stuck")?, MultiValue::new())),
        |_, _| Ok(()),
    );
    let error = call.await.unwrap_err();
    assert_eq!(error, CallError::Dead("stuck".to_string()));
    assert_eq!(notice.await.label, "stuck");
    assert!(link.is_dead());
    assert!(health.is_stuck());
    // A dead VM takes no more work.
    assert!(matches!(
        rig.call("stuck", "", "s", LONG).await,
        Err(CallError::Dead(_))
    ));
    // Dropping the owner does not wait for the stuck thread.
    let mut rig = rig;
    let lua = rig.lua.clone();
    drop(rig.actor.take());
    drop(rig);
    // The thread ends once `block` returns, and with it its hold on the VM.
    let weak = lua.weak();
    drop(lua);
    let deadline = Instant::now() + LONG;
    while weak.try_upgrade().is_some() || health.is_stuck() {
        assert!(Instant::now() < deadline, "the stuck thread never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A callback whose waiting call fires another callback of the same VM and
/// waits for it: the inner one is queued as its own coroutine, and nothing
/// deadlocks.
#[tokio::test]
async fn a_callback_that_fires_a_callback_of_its_own_vm_does_not_deadlock() {
    let rig = Rig::new();
    let link = rig.link();
    let fire = waiting_function(&rig.lua, "fire", move |_, arg: String| {
        let link = link.clone();
        Ok(async move {
            let inner = link.call(
                spec("inner", "s", Duration::from_secs(2)),
                CancellationToken::new(),
                Duration::from_secs(5),
                move |lua| {
                    let function: Function = lua.globals().get("inner")?;
                    Ok((function, MultiValue::from_vec(vec![arg.into_lua(lua)?])))
                },
                |_, values| first(values).to_string(),
            );
            inner.await.map_err(|e| e.to_string())
        })
    })
    .unwrap();
    rig.lua.globals().set("fire", fire).unwrap();
    rig.lua
        .load(
            r#"
            function inner(x) return "inner " .. x end
            function outer(x) return "outer saw " .. fire(x) end
        "#,
        )
        .exec()
        .unwrap();
    let answer = tokio::time::timeout(LONG, rig.call("outer", "hi", "s", LONG))
        .await
        .expect("no deadlock");
    assert_eq!(answer.unwrap(), "outer saw inner hi");
}

/// Dropping the owner ends the thread before it returns, and the VM goes
/// with the last handle.
#[tokio::test]
async fn dropping_the_owner_ends_the_thread_and_frees_the_vm() {
    struct Marker(Arc<AtomicUsize>);
    impl Drop for Marker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut rig = Rig::new();
    rig.lua.set_app_data(Marker(dropped.clone()));
    rig.lua
        .load("function park() sleep(60000) end function ok() return 'ok' end")
        .exec()
        .unwrap();
    assert_eq!(rig.call("ok", "", "s", LONG).await.unwrap(), "ok");
    let parked = rig.call("park", "", "s", LONG);
    let parked = tokio::spawn(parked);
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(rig.actor.take());
    // The parked callback's caller hears that it ended. Dropping the owner
    // ends the scopes and queues the shutdown, and the thread sees either
    // first: the callback's cancelled wait, or the end of the VM.
    let error = parked.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CallError::Gone | CallError::Cancelled),
        "the parked caller was not told it ended: {error:?}"
    );
    let lua = rig.lua.clone();
    drop(rig);
    drop(lua);
    assert_eq!(dropped.load(Ordering::SeqCst), 1, "the VM was not freed");
}

#[tokio::test]
async fn a_host_coroutine_resumed_by_script_code_fails_cleanly() {
    let rig = Rig::new();
    rig.lua
        .load(
            r#"
            function waiter() captured = coroutine.running(); sleep(200); return "late" end
            function meddler() return tostring(coroutine.resume(captured)) end
        "#,
        )
        .exec()
        .unwrap();
    let waiter = rig.call("waiter", "", "s", LONG);
    assert_eq!(rig.call("meddler", "", "s", LONG).await.unwrap(), "false");
    let error = waiter.await.unwrap_err();
    assert!(
        error.to_string().contains("resumed by script code"),
        "{error}"
    );
}

/// Regression: a host function that panicked unwound out of the actor. Its
/// callers heard "gone", which guard hooks read as no answer, the watchdog
/// later counted the dead thread as stuck for good, and nothing replaced
/// the VM. Now the VM ends at once: callers hear it crashed, the owner hears
/// of it, and the thread is never counted as stuck.
#[tokio::test]
async fn a_host_function_that_panics_ends_the_vm_and_is_not_stuck() {
    let rig = Rig::with(ActorOptions {
        name: "rb-lua-test".to_string(),
        grace: Duration::from_millis(50),
    });
    let notice = rig.death_notice();
    rig.lua
        .globals()
        .set(
            "boom",
            rig.lua
                .create_function(|_, ()| -> mlua::Result<()> { panic!("a binding bug") })
                .unwrap(),
        )
        .unwrap();
    rig.lua
        .load("function crash() boom() end function park() sleep(60000) end")
        .exec()
        .unwrap();
    let parked = rig.call("park", "", "s", LONG);
    let error = rig.call("crash", "", "s", LONG).await.unwrap_err();
    assert_eq!(error, CallError::Crashed("crash()".to_string()));
    // The callback parked beside it fails the same way. A hang is the test
    // runner's to report, not a wall-clock bound a loaded machine can pass.
    assert_eq!(parked.await, Err(CallError::Crashed("crash()".to_string())));
    let death = notice.await;
    assert_eq!(death.label, "crash()");
    assert_eq!(death.panic.as_deref(), Some("a binding bug"));
    let link = rig.link();
    assert!(link.is_dead());
    // Past the budget and the grace, the watchdog still finds nothing stuck.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(!link.slot.state.detached.load(Ordering::SeqCst));
    assert!(matches!(
        rig.call("park", "", "s", LONG).await,
        Err(CallError::Crashed(_))
    ));
}

/// Regression: the actor marked a callback as running before it had the
/// VM. Lua another thread ran meanwhile (a provider's key function) saw the
/// callback's session, and the watchdog counted the actor's wait for the VM
/// as the callback's run time and declared the VM dead.
#[tokio::test]
async fn a_callback_waiting_for_the_vm_is_neither_current_nor_watched() {
    let rig = Rig::with(ActorOptions {
        name: "rb-lua-test".to_string(),
        grace: Duration::from_millis(50),
    });
    rig.lua
        .load("function nap() sleep(100) return 'woke' end")
        .exec()
        .unwrap();
    let link = rig.link();
    let call = link.call(
        spec("nap", "s", Duration::from_millis(50)),
        CancellationToken::new(),
        LONG,
        |lua| Ok((lua.globals().get("nap")?, MultiValue::new())),
        |_, values| first(values).to_string(),
    );
    let call = tokio::spawn(call);
    // The callback waits. Another thread takes the VM before the wait ends
    // and keeps it past the callback's budget and grace.
    tokio::time::sleep(Duration::from_millis(30)).await;
    let other = {
        let lua = rig.lua.clone();
        std::thread::spawn(move || {
            lua.load("block(400) return tostring(session())")
                .eval::<String>()
                .unwrap()
        })
    };
    assert_eq!(call.await.unwrap().unwrap(), "woke");
    assert_eq!(
        other.join().unwrap(),
        "nil",
        "another thread saw the callback"
    );
    assert!(
        !link.is_dead(),
        "the wait for the VM was counted as run time"
    );
}

/// Regression: a callback's wall clock started when its future was first
/// polled. A passive handler's queue polls late, so a handler queued behind
/// a slow one ran well past its timeout.
#[tokio::test]
async fn a_callbacks_wall_clock_starts_when_it_is_queued() {
    let rig = Rig::new();
    rig.lua
        .load("function park() sleep(60000) end")
        .exec()
        .unwrap();
    let call = rig.call("park", "", "s", Duration::from_millis(200));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let answer = tokio::time::timeout(Duration::from_millis(100), call)
        .await
        .expect("the timeout counted from the call");
    assert_eq!(answer, Err(CallError::Timeout(Duration::from_millis(200))));
}
