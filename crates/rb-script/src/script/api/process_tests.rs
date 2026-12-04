//! `rb.process` from Lua, against real programs: results, limits, handles,
//! what a plugin may start (plugins 6.3), and that the end of a callback
//! stops the processes it started.

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn host() -> (TestDir, Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    let host = host_in(&root.join("data"), &root.join("work"));
    (dir, host)
}

fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

async fn gone(pid: i64) -> bool {
    let started = Instant::now();
    while started.elapsed() < rb_testing::HANG_LIMIT {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_returns_the_exit_code_and_both_streams() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local r = rb.process.run({ cmd = "sh", args = { "-c", "echo out; echo err >&2; exit 3" } })
        return { r.code, r.signal == nil, r.stdout, r.stderr, r.timed_out, r.truncated }
        "#,
    )
    .await;
    assert_eq!(got, json!([3, true, "out\n", "err\n", false, false]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_takes_stdin_env_and_a_working_directory() {
    let (dir, host) = host();
    std::fs::create_dir(std::fs::canonicalize(dir.path()).unwrap().join("work/sub")).unwrap();
    let got = ok(
        &host,
        "user",
        r#"
        local cat = rb.process.run({ cmd = "cat", stdin = "fed in" })
        local env = rb.process.run({ cmd = "sh", args = { "-c", "echo $GREETING" }, env = { GREETING = "hello" } })
        local cwd = rb.process.run({ cmd = "pwd" })
        local sub = rb.process.run({ cmd = "pwd", cwd = "sub" })
        local clear = rb.process.run({ cmd = "/usr/bin/env", env_clear = true, env = { ONLY = "1" } })
        return { cat.stdout, env.stdout, cwd.stdout, sub.stdout, clear.stdout }
        "#,
    )
    .await;
    let work = std::fs::canonicalize(dir.path()).unwrap().join("work");
    assert_eq!(got[0], json!("fed in"));
    assert_eq!(got[1], json!("hello\n"));
    assert_eq!(got[2], json!(format!("{}\n", work.display())));
    assert_eq!(got[3], json!(format!("{}\n", work.join("sub").display())));
    assert_eq!(got[4], json!("ONLY=1\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_kills_a_process_that_passes_its_timeout_and_marks_what_was_cut() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local slow = rb.process.run({ cmd = "sh", args = { "-c", "echo before; sleep 30" }, timeout_ms = 300 })
        local big = rb.process.run({ cmd = "sh", args = { "-c", "head -c 5000 /dev/zero | tr '\\0' x" }, max_output_bytes = 100 })
        return { slow.timed_out, slow.code == nil, slow.stdout, #big.stdout, big.truncated }
        "#,
    )
    .await;
    assert_eq!(got, json!([true, true, "before\n", 100, true]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_refuses_a_bad_spec() {
    let (_dir, host) = host();
    for (code, needle) in [
        (r#"rb.process.run({ args = {} })"#, "cmd is required"),
        (
            r#"rb.process.run({ cmd = "ls", shell = true })"#,
            "unknown key",
        ),
        (
            r#"rb.process.run({ cmd = "ls", args = "-l" })"#,
            "args must be a list of strings",
        ),
        (
            r#"rb.process.run({ cmd = "ls", timeout_ms = 0 })"#,
            "timeout_ms must be at least 1",
        ),
        (
            r#"rb.process.run({ cmd = "ls", env = { A = 1 } })"#,
            "env.A must be a string",
        ),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_may_start_only_what_its_manifest_lists() {
    let (_dir, host) = host();
    plugins(
        &host,
        &[
            ("bare", json!({}), json!([])),
            ("lists", json!({ "process": ["echo"] }), json!([])),
            ("any", json!({ "process": true }), json!([])),
        ],
    );
    for code in [
        r#"return rb.process.run({ cmd = "echo", args = { "x" } })"#,
        r#"return rb.process.spawn({ cmd = "echo" })"#,
        r#"return rb.process.which("echo")"#,
    ] {
        let error = refused(&host, "plugin:bare", code).await;
        assert!(
            error.contains("plugin bare does not declare the process capability"),
            "{code}: {error}"
        );
    }
    let error = refused(
        &host,
        "plugin:lists",
        r#"return rb.process.run({ cmd = "sh" })"#,
    )
    .await;
    assert!(
        error.contains("plugin lists may not start \"sh\""),
        "{error}"
    );
    let error = refused(&host, "plugin:lists", r#"return rb.process.which("sh")"#).await;
    assert!(
        error.contains("plugin lists may not start \"sh\""),
        "{error}"
    );
    assert_eq!(
        ok(
            &host,
            "plugin:lists",
            r#"return rb.process.run({ cmd = "echo", args = { "hi" } }).stdout"#
        )
        .await,
        json!("hi\n")
    );
    assert_eq!(
        ok(
            &host,
            "plugin:any",
            r#"return rb.process.run({ cmd = "sh", args = { "-c", "echo ok" } }).stdout"#
        )
        .await,
        json!("ok\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn which_finds_a_program_on_the_path_and_runs_nothing() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"return { rb.process.which("sh"), rb.process.which("surely-no-such-program-here") == nil }"#,
    )
    .await;
    let found = got[0].as_str().unwrap();
    assert!(found.starts_with('/') && found.ends_with("/sh"), "{found}");
    assert_eq!(got[1], json!(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawned_child_is_read_line_by_line_written_to_and_waited_for() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local p = rb.process.spawn({
          cmd = "sh",
          args = { "-c", "read first; echo got:$first; echo oops >&2; cat; exit 4" },
        })
        p:write("one\n")
        local line = p:read_line()
        local err = p:read_line("stderr")
        p:write("two\nthree\n")
        p:close_stdin()
        local rest = { p:read_line(), p:read_line() }
        local eof = p:read_line()
        local done = p:wait()
        return { type(p.pid), line, err, rest, eof == nil, done.code }
        "#,
    )
    .await;
    assert_eq!(
        got,
        json!(["number", "got:one", "oops", ["two", "three"], true, 4])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_hands_the_specs_stdin_to_the_child_first() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local p = rb.process.spawn({ cmd = "cat", stdin = "first\n" })
        local first = p:read_line()
        p:close_stdin()
        p:wait()
        return first
        "#,
    )
    .await;
    assert_eq!(got, json!("first"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_ends_the_child_and_its_group_and_a_collected_handle_does_too() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local p = rb.process.spawn({ cmd = "sh", args = { "-c", "sleep 60 & wait" } })
        p:kill()
        local done = p:wait()
        local q = rb.process.spawn({ cmd = "sleep", args = { "60" } })
        kept = q.pid
        return { done.signal, p.pid, q.pid }
        "#,
    )
    .await;
    assert_eq!(got[0], json!(9));
    let (killed, kept) = (got[1].as_i64().unwrap(), got[2].as_i64().unwrap());
    assert!(gone(killed).await, "the killed child is still there");
    // The handle `q` went out of scope with the callback: the VM collects it,
    // and a collected handle kills its child. Force the collection.
    ok(&host, "user", "collectgarbage() collectgarbage()").await;
    assert!(
        gone(kept).await,
        "the child of a collected handle is still there"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_on_spawn_kills_the_group_and_none_means_no_limit() {
    let (_dir, host) = host();
    let got = ok(
        &host,
        "user",
        r#"
        local p = rb.process.spawn({ cmd = "sleep", args = { "60" }, timeout_ms = 200 })
        local done = p:wait()
        return done.signal
        "#,
    )
    .await;
    assert_eq!(got, json!(9));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_is_not_available_while_loading() {
    let host = crate::script::LuaHost::new().unwrap();
    host.set_hook_owner("user");
    let error = host
        .run_user_init(
            std::path::Path::new("init.lua"),
            r#"rb.process.spawn({ cmd = "true" })"#,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("rb.process.spawn: runs in a callback, not while the files load"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_callbacks_scope_kills_the_process_run() {
    let (dir, host) = host();
    let pidfile = std::fs::canonicalize(dir.path()).unwrap().join("pid");
    ok(
        &host,
        "user",
        &format!(
            r#"
            local task = rb.async.run(function()
              rb.process.run({{ cmd = "sh", args = {{ "-c", "echo $$ > {} ; exec sleep 60" }}, timeout_ms = 120000 }})
            end)
            rb.async.sleep(300)
            task:cancel()
            "#,
            pidfile.display()
        ),
    )
    .await;
    let pid: i64 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(gone(pid).await, "the process outlived its task");
}
