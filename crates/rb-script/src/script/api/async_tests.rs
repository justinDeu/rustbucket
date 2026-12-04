//! `rb.async` and `rb.timer` from Lua: tasks that wait, their scopes and
//! sessions, and timers that run later (plugins 8).

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn host() -> (TestDir, Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let host = host_in(dir.path(), dir.path());
    (dir, host)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_runs_beside_its_caller_and_wait_returns_what_it_returned() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local order = {}
        local task = rb.async.run(function()
          rb.async.sleep(30)
          order[#order + 1] = "task"
          return "a", 2
        end)
        order[#order + 1] = "caller"
        local a, b = task:wait()
        return { order, a, b, task:done() }
        "#,
    )
    .await;
    assert_eq!(got, json!([["caller", "task"], "a", 2, true]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_raises_its_error_at_wait_and_done_says_when() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local task = rb.async.run(function() error("boom", 0) end)
        local before = task:done()
        local ok, err = pcall(task.wait, task)
        return { before, ok, err, task:done() }
        "#,
    )
    .await;
    assert_eq!(got, json!([false, false, "boom", true]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_task_stops_at_its_next_wait() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local reached = false
        local task = rb.async.run(function()
          rb.async.sleep(5000)
          reached = true
        end)
        rb.async.sleep(20)
        task:cancel()
        local ok, err = pcall(task.wait, task)
        return { reached, ok, tostring(err) }
        "#,
    )
    .await;
    assert_eq!(got, json!([false, false, "rb.Cancelled"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_waits_for_every_task_and_raises_the_first_error() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local started = os.clock()
        local tasks = {}
        for i = 1, 3 do
          tasks[i] = rb.async.run(function() rb.async.sleep(40) return i * 10 end)
        end
        local values = rb.async.all(tasks)
        local failing = {
          rb.async.run(function() rb.async.sleep(200) return 1 end),
          rb.async.run(function() rb.async.sleep(10) error("first", 0) end),
        }
        local ok, err = pcall(rb.async.all, failing)
        return { values, ok, err }
        "#,
    )
    .await;
    assert_eq!(got, json!([[10, 20, 30], false, "first"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_keeps_the_session_and_the_owner_of_its_creator() {
    let (_dir, host) = host();
    plugins(&host, &[("p", json!({}), json!([]))]);
    let got = run_as(
        &host,
        "plugin:p",
        "child-7",
        r#"
        local task = rb.async.run(function()
          rb.async.sleep(5)
          return { rb.session.id(), rb.plugin.name() }
        end)
        return task:wait()
        "#,
    )
    .await
    .unwrap();
    assert_eq!(got, json!(["child-7", "p"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_callback_scoped_task_ends_with_the_callback_and_a_session_scoped_one_does_not() {
    let (_dir, host) = host();
    ok(
        &host,
        "user",
        r#"
        ended = {}
        rb.async.run(function()
          rb.async.sleep(150)
          ended.callback = true
        end)
        rb.async.run(function()
          rb.async.sleep(150)
          ended.session = true
        end, { scope = "session" })
        "#,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The session task ran on after the callback returned, and the
    // callback's own task was cancelled with it.
    let ended = ok(
        &host,
        "user",
        r#"return { ended.callback == true, ended.session == true }"#,
    )
    .await;
    assert_eq!(ended, json!([false, true]));
}

#[test]
fn run_and_all_are_not_available_while_loading() {
    let host = crate::script::LuaHost::new().unwrap();
    host.set_hook_owner("user");
    for (code, name) in [
        ("rb.async.run(function() end)", "rb.async.run"),
        ("rb.async.all({})", "rb.async.all"),
        ("rb.async.sleep(1)", "rb.async.sleep"),
    ] {
        let error = host
            .run_user_init(std::path::Path::new("init.lua"), code)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!(
                "{name}: runs in a callback, not while the files load"
            )),
            "{error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_refuses_a_bad_scope() {
    let (_dir, host) = host();
    let error = refused(
        &host,
        "user",
        r#"rb.async.run(function() end, { scope = "forever" })"#,
    )
    .await;
    assert!(
        error.contains("scope must be callback, turn, session or plugin"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_calls_the_function_once_and_it_may_wait() {
    let (_dir, host) = host();
    ok(
        &host,
        "user",
        r#"
        fired = 0
        rb.timer.after(30, function()
          rb.async.sleep(10)
          fired = fired + 1
        end)
        "#,
    )
    .await;
    // A timer made in a callback ends with the plugin scope, not the callback.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(ok(&host, "user", "return fired").await, json!(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_repeats_until_cancelled_and_skips_ticks_it_is_too_slow_for() {
    let (_dir, host) = host();
    ok(
        &host,
        "user",
        r#"
        ticks, overlap, running = 0, false, false
        timer = rb.timer.every(100, function()
          if running then overlap = true end
          running = true
          ticks = ticks + 1
          rb.async.sleep(250)
          running = false
        end)
        "#,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    ok(&host, "user", "timer:cancel()").await;
    let (ticks, overlap) = {
        let got = ok(&host, "user", "return { ticks, overlap }").await;
        (got[0].as_i64().unwrap(), got[1].as_bool().unwrap())
    };
    // 250 ms ticks on a 100 ms period: about one tick in every three, never
    // two at once.
    assert!(!overlap, "two ticks ran at once");
    assert!((2..=5).contains(&ticks), "{ticks} ticks");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = ok(&host, "user", "return ticks").await;
    assert_eq!(after, json!(ticks), "a cancelled timer is stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tick_that_raises_is_logged_and_the_timer_goes_on() {
    let (_dir, host) = host();
    ok(
        &host,
        "user",
        r#"
        tries = 0
        rb.timer.every(100, function()
          tries = tries + 1
          error("tick failed")
        end)
        "#,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(550)).await;
    let tries = ok(&host, "user", "return tries").await.as_i64().unwrap();
    assert!(tries >= 3, "{tries}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_made_at_load_starts_after_the_load_in_the_top_level_session() {
    let (_dir, host) = host();
    // The user's init.lua runs at load: no callback, no session.
    host.set_hook_owner("user");
    host.run_user_init(
        std::path::Path::new("init.lua"),
        r#"
        seen = {}
        rb.timer.after(10, function() seen.session = rb.session.id() end)
        "#,
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        host.lua()
            .globals()
            .get::<mlua::Value>("seen")
            .unwrap()
            .is_table()
    );
    let held: Option<String> = host.lua().load("return seen.session").eval().unwrap();
    assert_eq!(held, None, "held until the load ends");
    host.start_timers();
    let started = Instant::now();
    loop {
        let session: Option<String> = host.lua().load("return seen.session").eval().unwrap();
        if let Some(session) = session {
            assert_eq!(session, "s1");
            break;
        }
        assert!(
            started.elapsed() < rb_testing::HANG_LIMIT,
            "the timer never fired"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_refuses_a_period_that_is_too_short_or_negative() {
    let (_dir, host) = host();
    let error = refused(&host, "user", "rb.timer.every(50, function() end)").await;
    assert!(error.contains("ms must be at least 100"), "{error}");
    let error = refused(&host, "user", "rb.timer.after(-1, function() end)").await;
    assert!(error.contains("ms must not be negative"), "{error}");
}
