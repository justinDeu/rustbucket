//! `rb.exec` from Lua: wrappers rewrite what `rb.process` starts, in order,
//! within a budget, and a failing one stops the process (plugins 6.4, 8.3).

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::json;
use std::sync::Arc;

fn host() -> (TestDir, Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    let host = host_in(&root.join("data"), &root.join("work"));
    (dir, host)
}

fn load(host: &crate::script::LuaHost, owner: &str, code: &str) {
    host.set_hook_owner(owner);
    host.run_user_init(std::path::Path::new("init.lua"), code)
        .unwrap_or_else(|e| panic!("load failed: {e}"));
}

const SHOW: &str =
    r#"return rb.process.run({ cmd = "sh", args = { "-c", "echo [$WRAPPED] [$ORDER]" } }).stdout"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_wrapper_puts_a_prefix_and_variables_in_front_of_every_process() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("mark", { prefix = { "env", "WRAPPED=yes" }, env = { ORDER = "t" } })"#,
    );
    assert_eq!(ok(&host, "user", SHOW).await, json!("[yes] [t]\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_wrapper_can_remove_variables() {
    let (_dir, host) = host();
    // SAFETY: tests of this file do not read this variable concurrently.
    #[expect(
        clippy::disallowed_methods,
        reason = "ratchet: a test changes the process environment"
    )]
    unsafe {
        std::env::set_var("RB_EXEC_TEST_SECRET", "s3cret")
    };
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("scrub", { env_remove = { "RB_EXEC_TEST_SECRET" } })"#,
    );
    assert_eq!(
        ok(
            &host,
            "user",
            r#"return rb.process.run({ cmd = "sh", args = { "-c", "echo [$RB_EXEC_TEST_SECRET]" } }).stdout"#
        )
        .await,
        json!("[]\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_wrapper_gets_the_spec_and_returns_the_rewritten_one() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"
        seen = {}
        rb.exec.register_wrapper("fn", function(spec)
          seen.program = spec.program
          seen.purpose = spec.purpose
          seen.args = table.concat(spec.args, " ")
          spec.env.WRAPPED = "fn"
          spec.program, spec.args = "env", { "X=1", spec.program, table.unpack(spec.args) }
          return spec
        end)
        "#,
    );
    assert_eq!(ok(&host, "user", SHOW).await, json!("[fn] []\n"));
    let seen = ok(
        &host,
        "user",
        "return { seen.program, seen.purpose, seen.args }",
    )
    .await;
    assert_eq!(seen, json!(["sh", "helper", "-c echo [$WRAPPED] [$ORDER]"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrappers_apply_by_priority_and_the_highest_is_outermost() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"
        rb.exec.register_wrapper("late", function(spec)
          spec.env.ORDER = (spec.env.ORDER or "") .. "B"
          return spec
        end, { priority = 90 })
        rb.exec.register_wrapper("early", function(spec)
          spec.env.ORDER = (spec.env.ORDER or "") .. "A"
          return spec
        end, { priority = 10 })
        rb.exec.register_wrapper("middle", function(spec)
          spec.env.ORDER = (spec.env.ORDER or "") .. "M"
          return spec
        end)
        "#,
    );
    assert_eq!(ok(&host, "user", SHOW).await, json!("[] [AMB]\n"));
    let listed = ok(
        &host,
        "user",
        r#"
        local names = {}
        for _, w in ipairs(rb.exec.list_wrappers()) do names[#names + 1] = w.name .. ":" .. w.priority .. ":" .. w.owner end
        return names
        "#,
    )
    .await;
    assert_eq!(
        listed,
        json!(["early:10:user", "middle:50:user", "late:90:user"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purposes_limit_a_wrapper_to_some_kinds_of_process() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"
        rb.exec.register_wrapper("tools-only", { env = { WRAPPED = "tool" } }, { purposes = { "tool" } })
        rb.exec.register_wrapper("helpers", { env = { ORDER = "helper" } }, { purposes = { "helper", "hook" } })
        "#,
    );
    assert_eq!(ok(&host, "user", SHOW).await, json!("[] [helper]\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrapper_that_raises_or_overruns_stops_the_process() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("bad", function(spec) error("no sandbox today", 0) end)"#,
    );
    let error = refused(&host, "user", SHOW).await;
    assert!(
        error.contains("the exec wrapper bad failed: no sandbox today"),
        "{error}"
    );

    let (_dir, host) = self::host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("slow", function(spec) while true do end end)"#,
    );
    let error = refused(&host, "user", SHOW).await;
    assert!(error.contains("the exec wrapper slow failed"), "{error}");
    assert!(error.contains("100 ms"), "{error}");

    let (_dir, host) = self::host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("waits", function(spec) rb.async.sleep(1) return spec end)"#,
    );
    let error = refused(&host, "user", SHOW).await;
    assert!(error.contains("the exec wrapper waits failed"), "{error}");

    let (_dir, host) = self::host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("junk", function(spec) return { colour = "red" } end)"#,
    );
    let error = refused(&host, "user", SHOW).await;
    assert!(error.contains("unknown key \"colour\""), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_needs_the_exec_wrap_grant() {
    let (_dir, host) = host();
    plugins(
        &host,
        &[
            ("plain", json!({}), json!([])),
            ("sandbox", json!({}), json!([grant("exec_wrap")])),
        ],
    );
    host.set_hook_owner("plugin:plain");
    let error = host
        .run_user_init(
            std::path::Path::new("init.lua"),
            r#"rb.exec.register_wrapper("w", { prefix = { "env" } })"#,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("plugin plain needs the exec_wrap grant to add an exec wrapper"),
        "{error}"
    );
    load(
        &host,
        "plugin:sandbox",
        r#"rb.exec.register_wrapper("w", { env = { WRAPPED = "granted" } })"#,
    );
    assert_eq!(ok(&host, "user", SHOW).await, json!("[granted] []\n"));
    let listed = ok(&host, "user", r#"return rb.exec.list_wrappers()[1].owner"#).await;
    assert_eq!(listed, json!("plugin:sandbox"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_is_refused_after_the_freeze_and_for_bad_input() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("one", { prefix = { "env" } })"#,
    );
    for (code, needle) in [
        (
            r#"rb.exec.register_wrapper("one", { prefix = { "env" } })"#,
            "already registered by user",
        ),
        (
            r#"rb.exec.register_wrapper("Bad Name", { prefix = { "env" } })"#,
            "a name is 1 to 64",
        ),
        (
            r#"rb.exec.register_wrapper("x", 3)"#,
            "must be a function or a table",
        ),
        (
            r#"rb.exec.register_wrapper("x", { argv = {} })"#,
            "unknown key \"argv\"",
        ),
        (
            r#"rb.exec.register_wrapper("x", {}, { purposes = { "dream" } })"#,
            "is not one of tool, hook",
        ),
        (
            r#"rb.exec.register_wrapper("x", {}, { priority = "high" })"#,
            "priority must be an integer",
        ),
    ] {
        host.set_hook_owner("user");
        let error = host
            .run_user_init(std::path::Path::new("init.lua"), code)
            .unwrap_err()
            .to_string();
        assert!(error.contains(needle), "{code}: {error}");
    }
    host.api.exec.freeze();
    host.set_hook_owner("user");
    let error = host
        .run_user_init(
            std::path::Path::new("init.lua"),
            r#"rb.exec.register_wrapper("late", { prefix = { "env" } })"#,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("registry frozen: use /reload"), "{error}");
}

// `rb.process.spawn` starts the process on the VM's own thread, which holds
// the VM's lock: a function wrapper runs there in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_wrapper_runs_for_a_process_spawned_on_the_vms_own_thread() {
    let (_dir, host) = host();
    load(
        &host,
        "user",
        r#"rb.exec.register_wrapper("fn", function(spec)
             spec.env.WRAPPED = "by-fn"
             return spec
           end)"#,
    );
    let got = ok(
        &host,
        "user",
        r#"
        local p = rb.process.spawn({ cmd = "sh", args = { "-c", "echo [$WRAPPED]" } })
        local line = p:read_line()
        p:wait()
        return line
        "#,
    )
    .await;
    assert_eq!(got, json!("[by-fn]"));
}
