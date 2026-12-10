//! Tests of the surface machinery through the Lua API: the hook wrapper's
//! ranks, `ctx.default` chains, budgets, the error path and replacements.

use super::*;
use crate::claims::PluginRootKind;

/// A host with a demo surface defined, named `demo` with a `card` hook and a
/// `row` hook, and its option defaults in place.
fn demo_host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    define_demo_surface(&host);
    host
}

/// The same host with the hook ceilings replaced, for the tests that need a
/// deadline that fires inside one call.
fn demo_host_with_budget(budget: UiLuaBudget) -> UiLuaHost {
    let host = UiLuaHost::new().expect("host").with_budget(budget);
    define_demo_surface(&host);
    host
}

fn define_demo_surface(host: &UiLuaHost) {
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                rb.ui.surface.define("demo", {
                  version = 2,
                  groups = { "part" },
                  option = { prefix = "P" },
                  hooks = {
                    card = { class = "card", keys = { "shell", "grep" } },
                    row = "row",
                  },
                })
                "#,
                )
                .eval::<()>()
        })
        .expect("define demo");
}

fn set_hook(host: &UiLuaHost, owner: rb_lua::Owner, label: &str, call: &str) {
    host.vm
        .with_root(rb_lua::Root::new(owner, label), || {
            host.lua.load(call).eval::<()>()
        })
        .expect("set hook");
}

fn call(host: &UiLuaHost, call: &str) -> mlua::Result<mlua::Value> {
    host.lua.load(call).eval::<mlua::Value>()
}

fn call_multi(host: &UiLuaHost, call: &str) -> mlua::Result<Vec<mlua::Value>> {
    Ok(host.lua.load(call).eval::<mlua::MultiValue>()?.into_vec())
}

fn string_of(value: &mlua::Value) -> String {
    match value {
        mlua::Value::String(s) => s.to_string_lossy().to_string(),
        other => panic!("a string, not {other:?}"),
    }
}

fn integer_of(value: &mlua::Value) -> i64 {
    match value {
        mlua::Value::Integer(n) => *n,
        other => panic!("an integer, not {other:?}"),
    }
}

fn toasts(host: &UiLuaHost) -> Vec<(String, String)> {
    host.registries
        .effects
        .drain()
        .into_iter()
        .filter_map(|effect| match effect {
            UiEffect::Notify(toast) => Some((toast.level.as_str().to_string(), toast.text)),
            _ => None,
        })
        .collect()
}

/// The builtin counter the test chunks share: `_builtin` returns
/// `builtin<n>` with n its call count.
const BUILTIN_COUNTER: &str = r#"
local n = 0
_builtin = function(vm, ctx)
  n = n + 1
  return { text = "builtin" .. n, rows = {} }
end
"#;

#[test]
fn a_hook_decorates_the_builtin_through_ctx_default() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    // A plugin hook wraps the built-in, a user hook wraps the plugin's: the
    // user's `default` runs the plugin, whose `default` runs the built-in.
    set_hook(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          local node = ctx.default()
          node.text = node.text .. ":plugin"
          return node
        end, { key = "shell" })
        "#,
    );
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          local node = ctx.default()
          node.text = "user(" .. node.text .. ")"
          node.count = vm.count
          node.p = ctx.opts.prefix
          node.w = ctx.width
          node.k = ctx.key
          return node
        end, { key = "shell" })
        "#,
    );
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell",
            { count = 7 }, _builtin, 80)"#,
    )
    .expect("call");
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "user(builtin1:plugin)");
    assert_eq!(integer_of(&out.get("count").unwrap()), 7);
    assert_eq!(out.get::<String>("p").unwrap(), "P", "the declared default");
    assert_eq!(integer_of(&out.get("w").unwrap()), 80);
    assert_eq!(out.get::<String>("k").unwrap(), "shell");
    assert_eq!(
        out.get::<String>("src").unwrap(),
        "demo.card[shell] (user)",
        "the winning hook is tagged on the node"
    );
    // The same call again is the cached one: the built-in does not run.
    let again = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell",
            { count = 7 }, _builtin, 80)"#,
    )
    .expect("call");
    let mlua::Value::Table(again) = again else {
        panic!("{again:?}")
    };
    assert_eq!(
        again.get::<String>("text").unwrap(),
        "user(builtin1:plugin)",
        "cached: the built-in ran once"
    );
    // Another width is another cache key: the built-in runs again.
    let wider = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell",
            { count = 7 }, _builtin, 100)"#,
    )
    .expect("call");
    let mlua::Value::Table(wider) = wider else {
        panic!("{wider:?}")
    };
    assert_eq!(
        wider.get::<String>("text").unwrap(),
        "user(builtin2:plugin)"
    );
    // A `nil` hook falls through to the built-in; `false` draws nothing.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"rb.ui.hook.set("demo.row", function(vm, ctx) return nil end)"#,
    );
    let fell = call(
        &host,
        r#"
        local out = rb.ui.hook.call("demo.row", "*", {}, _builtin, 80)
        return out.text
        "#,
    )
    .expect("call");
    assert_eq!(string_of(&fell), "builtin3", "nil falls to the built-in");
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"rb.ui.hook.set("demo.row", function(vm, ctx) return false end)"#,
    );
    let none = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { }, _builtin, 80)"#,
    )
    .expect("call");
    assert_eq!(none, mlua::Value::Boolean(false));
}

#[test]
fn a_failing_hook_draws_the_builtin_uncached_and_reports_each_error_once() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::Bundled);
    set_hook(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        _hits = 0
        rb.ui.hook.set("demo.card", function(vm, ctx)
          _hits = _hits + 1
          error("boom")
        end)
        "#,
    );
    for expect_builtin in [1, 2, 3, 4] {
        let out = call(
            &host,
            r#"rb.ui.hook.call("demo.card", "*", {}, _builtin, 80)"#,
        )
        .expect("an error of one hook never fails the call");
        let mlua::Value::Table(out) = out else {
            panic!("{out:?}")
        };
        assert_eq!(
            out.get::<String>("text").unwrap(),
            format!("builtin{expect_builtin}"),
            "every call runs the built-in: nothing was cached"
        );
    }
    assert_eq!(
        integer_of(&call(&host, "return _hits").unwrap()),
        3,
        "the fourth call found the hook disabled"
    );
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        1,
        "the same error is reported once: {toasts:?}"
    );
    assert_eq!(toasts[0].0, "error");
    assert!(
        toasts[0].1.starts_with("E: hook demo.card (plugin:foo): ")
            && toasts[0].1.ends_with(": boom. Built-in shown."),
        "the format is `E: hook <hook>: <msg>. Built-in shown.`: {}",
        toasts[0].1
    );
    assert!(
        !toasts[0].1.contains("stack traceback"),
        "no traceback in a toast: {}",
        toasts[0].1
    );
    let diagnostics = host.registries.diagnostics.lock().unwrap();
    assert!(
        diagnostics.all().iter().any(|d| d.kind
            == crate::diagnostics::UiDiagnosticKind::CallbackError
            && d.message.contains("demo.card")),
        "the error also lands in the diagnostics"
    );
    drop(diagnostics);
    // Three errors in a row disabled the hook: a fifth call, on a fresh vm
    // so it is not the fourth's cached result, does not run it.
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "*", { fresh = true }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "builtin5");
    assert_eq!(
        integer_of(&call(&host, "return _hits").unwrap()),
        3,
        "the disabled hook was not called"
    );
    let values = call_multi(
        &host,
        r#"
        local rows = rb.ui.hook.list()
        return rows[1].disabled, rows[1].last_error, rows[1].calls
        "#,
    )
    .unwrap();
    assert_eq!(values[0], mlua::Value::Boolean(true));
    assert!(
        string_of(&values[1]).ends_with("boom"),
        "the last error is the hook's message: {}",
        string_of(&values[1])
    );
    assert_eq!(
        integer_of(&values[2]),
        3,
        "the disabled call is not counted"
    );
}

#[test]
fn an_error_raised_below_a_decorator_blames_only_the_frame_that_raised_it() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    // A plugin hook that always errors, under a user decorator whose
    // `ctx.default` the error unwinds through.
    set_hook(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        _hits = 0
        rb.ui.hook.set("demo.card", function(vm, ctx)
          _hits = _hits + 1
          error("lower broke")
        end, { key = "shell" })
        "#,
    );
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          local node = ctx.default()
          node.text = node.text .. ":user"
          return node
        end, { key = "shell" })
        "#,
    );
    for i in 1..=3 {
        let out = call(
            &host,
            &format!(r#"rb.ui.hook.call("demo.card", "shell", {{ n = {i} }}, _builtin, 80)"#),
        )
        .expect("an error below never fails the call");
        let mlua::Value::Table(out) = out else {
            panic!("{out:?}")
        };
        // The decorator never finished: the built-in stands alone.
        assert_eq!(
            out.get::<String>("text").unwrap(),
            format!("builtin{i}"),
            "the fallback is the built-in"
        );
    }
    let toasts = toasts(&host);
    assert_eq!(toasts.len(), 1, "one blamed frame, one report: {toasts:?}");
    assert!(
        toasts[0].1.contains("(plugin:foo)") && !toasts[0].1.contains("(user)"),
        "the error is the plugin hook's, not the decorator's: {}",
        toasts[0].1
    );
    // Three errors disabled the plugin hook; the decorator above it still
    // stands, and now that nothing below it errors it draws.
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell", { n = 4 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(
        out.get::<String>("text").unwrap(),
        "builtin4:user",
        "the decorator survived the errors below it"
    );
    let values = call_multi(
        &host,
        r#"
        local rows = {}
        for _, row in ipairs(rb.ui.hook.list()) do
          rows[row.owner] = row
        end
        return rows["plugin:foo"].disabled, rows["plugin:foo"].calls,
               rows["user"].disabled, rows["user"].calls
        "#,
    )
    .unwrap();
    assert_eq!(values[0], mlua::Value::Boolean(true), "the plugin hook");
    assert_eq!(integer_of(&values[1]), 3, "three runs, then disabled");
    assert_eq!(
        values[2],
        mlua::Value::Boolean(false),
        "the decorator was never disabled"
    );
    assert_eq!(integer_of(&values[3]), 4, "the decorator ran every call");
}

#[test]
fn a_hook_is_charged_for_its_own_time_not_its_children() {
    let host = demo_host();
    // A built-in that burns about 30 ms of CPU — far over the card budget
    // of 8 ms — under a decorator that does almost nothing.
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx)
          local until_ = os.clock() + 0.03
          while os.clock() < until_ do end
          return { text = "slow", rows = {} }
        end
        "#,
        )
        .eval::<()>()
        .unwrap();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          local node = ctx.default()
          node.text = node.text .. "!"
          return node
        end, { key = "shell" })
        "#,
    );
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell", { n = 1 }, _builtin, 80)"#,
    )
    .expect("call");
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "slow!");
    let values = call_multi(
        &host,
        r#"local row = rb.ui.hook.list()[1]
           return row.calls, row.max_us, row.over_budget"#,
    )
    .unwrap();
    assert_eq!(integer_of(&values[0]), 1);
    assert!(
        integer_of(&values[1]) < 8_000,
        "the decorator is charged its own time, not the built-in's 30 ms: {} µs",
        integer_of(&values[1])
    );
    assert_eq!(
        integer_of(&values[2]),
        0,
        "the built-in's time never puts the hook over its budget"
    );
    assert!(toasts(&host).is_empty(), "nothing to warn about");
}

#[test]
fn each_frame_of_a_deep_chain_is_charged_its_own_time() {
    let host = demo_host();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx) return { text = "b", rows = {} } end
        "#,
        )
        .eval::<()>()
        .unwrap();
    // Three frames of hooks above the built-in, highest rank first. What
    // each is charged is scripted, innermost first and counting the frames
    // below it as a measured call does: built-in 100 µs, plugin 6 ms of its
    // own, user 3 ms of its own, project 1 ms of its own.
    let frames = [
        (rb_lua::Owner::Project, "project"),
        (rb_lua::Owner::User, "user"),
        (rb_lua::Owner::Plugin("foo".into()), "plugin"),
    ];
    for (owner, label) in &frames {
        let body = r#"
            rb.ui.hook.set("demo.row", function(vm, ctx)
              return ctx.default()
            end)
            "#;
        set_hook(&host, owner.clone(), label, body);
    }
    crate::surface::scripted_frame_us::set(&[100, 6_100, 9_100, 10_100]);
    let out = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(string_of(&out), "b", "the chain drew");
    let values = call_multi(
        &host,
        r#"
        local own = {}
        for _, row in ipairs(rb.ui.hook.list()) do own[row.owner] = row.max_us end
        return own["project"], own["user"], own["plugin:foo"]
        "#,
    )
    .unwrap();
    // Each frame is charged its own slice, whatever ran below it: the
    // outermost is the one a cumulative count used to saturate to zero.
    let own: Vec<i64> = values.iter().map(integer_of).collect();
    assert_eq!(own, [1_000, 3_000, 6_000], "each frame its own slice");
}

#[test]
fn a_hook_that_calls_default_twice_runs_what_is_below_once() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    set_hook(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        _below = 0
        rb.ui.hook.set("demo.card", function(vm, ctx)
          _below = _below + 1
          local node = ctx.default()
          node.text = node.text .. ":p"
          return node
        end, { key = "shell" })
        "#,
    );
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          local a = ctx.default()
          local b = ctx.default()
          assert(a.text == b.text, "the second default is the first's answer")
          b.text = b.text .. ":2"
          return b
        end, { key = "shell" })
        "#,
    );
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "shell", { n = 1 }, _builtin, 80)"#,
    )
    .expect("call");
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "builtin1:p:2");
    assert_eq!(
        integer_of(&call(&host, "return _below").unwrap()),
        1,
        "the hook below ran once, not once per `ctx.default`"
    );
    let values = call_multi(
        &host,
        r#"
        local rows = {}
        for _, row in ipairs(rb.ui.hook.list()) do
          rows[row.owner] = row
        end
        return rows["plugin:foo"].calls, rows["user"].calls
        "#,
    )
    .unwrap();
    assert_eq!(integer_of(&values[0]), 1, "the plugin hook, once");
    assert_eq!(integer_of(&values[1]), 1, "the user hook, once");
}

#[test]
fn a_call_with_no_hooks_never_touches_the_cache_or_rebuilds_opts() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    host.lua
        .load(
            r#"
            for i = 1, 2000 do
              rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80)
            end
            "#,
        )
        .eval::<()>()
        .expect("calls");
    assert!(toasts(&host).is_empty(), "nothing ran that could be blamed");
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(
            surfaces.cache_len(),
            0,
            "an empty chain is never cached: the built-in alone draws"
        );
        assert_eq!(
            surfaces.opts_built(),
            1,
            "the opts base is built once, not per call"
        );
        assert_eq!(
            surfaces.hashed(),
            0,
            "a vm is never hashed: there is no cache to key without a hook"
        );
        assert_eq!(
            surfaces.opts_copied(),
            0,
            "no per-call opts copy: the built-in reads the parked base"
        );
    }
    // The 2001st draw is the built-in's 2001st run: no call before it was
    // served from anywhere.
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 2001 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "builtin2001");
}

#[test]
fn a_hook_writing_through_ctx_opts_changes_no_later_call() {
    let host = demo_host();
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                rb.ui.surface.define("nested", {
                  version = 1,
                  groups = { "part" },
                  option = { sub = { x = "base" } },
                  hooks = { row = { class = "row", keys = { "shell", "grep" } } },
                })
                "#,
                )
                .eval::<()>()
        })
        .expect("define nested");
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx) return { text = ctx.opts.sub.x } end
        "#,
        )
        .eval::<()>()
        .unwrap();
    // The hook sits on one key and writes through the opts table it was
    // handed — not to its top, which the copy always covered, but to a
    // table under it — then falls through to the built-in, which reads the
    // same field. A call of another key runs no hook at all, so its
    // built-in reads the parked base straight: if the write reached the
    // base through a shared sub-table, that call would see it.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("nested.row", function(vm, ctx)
          ctx.opts.sub.x = "wrecked"
          return nil
        end, { key = "shell" })
        "#,
    );
    let out = call(
        &host,
        r#"return rb.ui.hook.call("nested.row", "shell", { n = 1 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(
        string_of(&out),
        "wrecked",
        "the hook's own call sees what it wrote"
    );
    let out = call(
        &host,
        r#"return rb.ui.hook.call("nested.row", "grep", { n = 2 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(
        string_of(&out),
        "base",
        "a nested write reached only that call's copy, not the parked base"
    );
}

#[test]
fn the_cache_holds_a_picker_and_one_hooks_churn_spares_another() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return { text = "row" .. vm.n, rows = {} }
        end)
        "#,
    );
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.card", function(vm, ctx)
          return { text = "card" .. vm.n, rows = {} }
        end)
        "#,
    );
    // A picker's 600 rows all fit: every one is a hit the next pass.
    host.lua
        .load(
            r#"
            for i = 1, 600 do
              rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80)
            end
            "#,
        )
        .eval::<()>()
        .unwrap();
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(surfaces.cache_len_of("demo.row"), 600);
    }
    let again = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(
        string_of(&again),
        "row1",
        "the first row again is the cached one"
    );
    // One hook's churn — a re-render of 2000 rows — never evicts another
    // hook's entries.
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.card", "*", { n = 7 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "card7");
    host.lua
        .load(
            r#"
            for i = 1000, 3000 do
              rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80)
            end
            "#,
        )
        .eval::<()>()
        .unwrap();
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(
            surfaces.cache_len_of("demo.row"),
            1024,
            "the row cache is bounded"
        );
        assert_eq!(
            surfaces.cache_len_of("demo.card"),
            1,
            "the card's entry survived the rows' churn"
        );
    }
    let again = call(
        &host,
        r#"return rb.ui.hook.call("demo.card", "*", { n = 7 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(string_of(&again), "card7", "still the cached card");
}

#[test]
fn a_cached_node_is_handed_out_as_a_copy() {
    let host = demo_host();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return { text = "node", rows = {} }
        end)
        "#,
    );
    let first = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(first) = first else {
        panic!("{first:?}")
    };
    // The caller decorates what it was handed: the cache entry must not
    // see it.
    first.raw_set("text", "wrecked").unwrap();
    let second = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(second) = second else {
        panic!("{second:?}")
    };
    assert_eq!(
        second.get::<String>("text").unwrap(),
        "node",
        "the hit is a fresh copy, not the table the caller corrupted"
    );
}

/// The node copy counter, read as a delta: only the wrapper's deep copies
/// move it, one per table they build. It counts on the calling thread, so
/// parallel tests cannot land in each other's deltas.
fn node_copies() -> u64 {
    crate::surface::NODE_COPIES.with(|count| count.get())
}

#[test]
fn a_miss_copies_each_drawn_node_once_and_a_hit_serves_one_copy() {
    let host = demo_host();
    // One table per node, so the counter reads nodes, not nested parts.
    host.lua
        .load(
            r#"
            local n = 0
            _builtin = function(vm, ctx)
              n = n + 1
              return { text = "b" .. n }
            end
            "#,
        )
        .eval::<()>()
        .unwrap();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          local node = ctx.default()
          node.text = node.text .. ":u"
          return node
        end)
        "#,
    );
    let before = node_copies();
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    let misses = node_copies() - before;
    assert_eq!(
        out.get::<String>("text").unwrap(),
        "b1:u",
        "the miss drew through the hook"
    );
    // Two nodes were drawn — the built-in's and the hook's decorated one —
    // and each is copied exactly once, parked for its memo. Storing the
    // run's result in the cache adds no second walk: the cache takes the
    // top memo's copy whole.
    assert_eq!(
        misses, 2,
        "a miss copies each drawn node once (the memo parks), nothing more"
    );
    let before = node_copies();
    let hit = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(hit) = hit else {
        panic!("{hit:?}")
    };
    let hits = node_copies() - before;
    assert_eq!(hit.get::<String>("text").unwrap(), "b1:u");
    assert_eq!(hits, 1, "a hit serves one fresh copy of the cached node");
    let surfaces = host.registries.surfaces.lock().unwrap();
    assert_eq!(surfaces.cache_len_of("demo.row"), 1);
}

#[test]
fn a_node_too_deep_to_copy_draws_as_it_is_and_is_never_cached() {
    let host = demo_host();
    // COPY_DEPTH is 64: a hook 70 tables deep cannot be handed to two
    // callers as separate tables, so nothing may error on it — it draws as
    // it is, and it never enters the cache.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        local function deep(n)
          if n == 0 then return { bottom = "b" } end
          return { v = deep(n - 1) }
        end
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return deep(70)
        end)
        "#,
    );
    let draw = r#"
    local out = rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)
    local cur, depth = out, 0
    while type(cur.v) == "table" do
      cur = cur.v
      depth = depth + 1
    end
    return cur.bottom, depth
    "#;
    let drawn = call_multi(&host, draw).unwrap();
    assert_eq!(
        string_of(&drawn[0]),
        "b",
        "the deep node draws, not an error"
    );
    assert_eq!(integer_of(&drawn[1]), 70, "all of it, to the bottom");
    let drawn = call_multi(&host, draw).unwrap();
    assert_eq!(
        string_of(&drawn[0]),
        "b",
        "the second draw has no cache to come from and draws again"
    );
    let surfaces = host.registries.surfaces.lock().unwrap();
    assert_eq!(
        surfaces.cache_len_of("demo.row"),
        0,
        "a value that cannot be isolated is never cached"
    );
    assert!(
        toasts(&host).is_empty(),
        "an uncopyable node is not an error"
    );
}

#[test]
fn a_proxy_or_cyclic_vm_draws_uncached_and_a_rev_is_the_vm() {
    let host = demo_host();
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return { text = "row" .. tostring(vm.n), rows = {} }
        end)
        "#,
    );
    // A proxy vm: a metatable between the wrapper and the data. It draws,
    // every time, and nothing is cached under it.
    let out = call(
        &host,
        r#"
        local proxy = setmetatable({ n = 1 }, { __index = { extra = true } })
        return rb.ui.hook.call("demo.row", "*", proxy, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(string_of(&out), "row1");
    let out = call(
        &host,
        r#"
        local proxy = setmetatable({ n = 1 }, { __index = { extra = true } })
        return rb.ui.hook.call("demo.row", "*", proxy, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(
        string_of(&out),
        "row1",
        "the same proxy again runs the hook: nothing was cached"
    );
    // A cyclic vm draws too — the walk gives up, the call does not.
    let out = call(
        &host,
        r#"
        local vm = { n = 2 }
        vm.self = vm
        return rb.ui.hook.call("demo.row", "*", vm, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(string_of(&out), "row2");
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(
            surfaces.cache_len_of("demo.row"),
            0,
            "no uncacheable vm left an entry"
        );
    }
    // A vm with a `_rev` field hashes the revision with its `id`, however
    // big it is.
    let out = call(
        &host,
        r#"
        local vm = { id = "m1", _rev = 1, payload = string.rep("x", 200) }
        return rb.ui.hook.call("demo.row", "*", vm, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(string_of(&out), "rownil", "a vm without n draws rownil");
    let out = call(
        &host,
        r#"
        local vm = { id = "m1", _rev = 1, payload = string.rep("y", 200) }
        return rb.ui.hook.call("demo.row", "*", vm, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(
        string_of(&out),
        "rownil",
        "the same id and revision with another payload is the cached one"
    );
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(surfaces.cache_len_of("demo.row"), 1, "the rev vm cached");
    }
    // A `_rev` without an `id` stands for nothing: the full walk runs, so
    // the payload is what separates the vms.
    for payload in ["z", "w"] {
        let out = call(
            &host,
            &format!(
                r#"return rb.ui.hook.call("demo.row", "*",
                       {{ _rev = 1, payload = "{payload}" }}, _builtin, 80).text"#
            ),
        )
        .unwrap();
        assert_eq!(string_of(&out), "rownil");
    }
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(
            surfaces.cache_len_of("demo.row"),
            3,
            "a bare _rev did not collapse two payloads"
        );
    }
    // Two ids at one revision are two entries, and a moved revision of one
    // id draws anew.
    let values = call_multi(
        &host,
        r#"
        return rb.ui.hook.call("demo.row", "*", { id = "a", _rev = 1, n = 1 }, _builtin, 80).text,
               rb.ui.hook.call("demo.row", "*", { id = "b", _rev = 1, n = 2 }, _builtin, 80).text,
               rb.ui.hook.call("demo.row", "*", { id = "a", _rev = 2, n = 5 }, _builtin, 80).text
        "#,
    )
    .unwrap();
    assert_eq!(string_of(&values[0]), "row1");
    assert_eq!(
        string_of(&values[1]),
        "row2",
        "another vm at the same revision is not the first one's cache entry"
    );
    assert_eq!(
        string_of(&values[2]),
        "row5",
        "a moved revision of the same id draws anew"
    );
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        assert_eq!(surfaces.cache_len_of("demo.row"), 6);
    }
}

#[test]
fn restore_refuses_an_authority_below_the_replacer() {
    let host = demo_host();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                    rb.ui.surface.define("demo", {
                      version = 2,
                      groups = { "part" },
                      option = {},
                      hooks = { row = "row" },
                      replace = true,
                    })
                    "#,
                )
                .eval::<()>()
        })
        .expect("redefine with replace");
    // The user's file installed the replacement: a plugin ranks below it.
    host.vm
        .with_root(rb_lua::Root::new(rb_lua::Owner::User, "user"), || {
            host.lua
                .load(
                    r#"
                    rb.ui.replace("demo", {
                      show = function(vm, ctx) return { text = "replaced" } end,
                    })
                    "#,
                )
                .eval::<()>()
        })
        .expect("replace");
    let error = host
        .vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::Plugin("foo".into()), "plugin"),
            || host.lua.load(r#"rb.ui.restore("demo")"#).eval::<bool>(),
        )
        .expect_err("a plugin cannot take down the user's replacement");
    assert!(error.to_string().contains("ranks above"), "{error}");
    assert!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .replacement("demo")
            .is_some(),
        "the refused restore left the replacement standing"
    );
    // The authority that installed it still can.
    let restored = host
        .vm
        .with_root(rb_lua::Root::new(rb_lua::Owner::User, "user"), || {
            host.lua.load(r#"rb.ui.restore("demo")"#).eval::<bool>()
        })
        .expect("the replacer restores");
    assert!(restored);
    assert!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .replacement("demo")
            .is_none()
    );
}

/// The demo surface redefined to allow replacements, the shape the shipped
/// pickers take: `replace = true`, one hook.
fn replaceable_demo_host() -> UiLuaHost {
    let host = demo_host();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                    rb.ui.surface.define("demo", {
                      version = 3,
                      groups = { "part" },
                      option = {},
                      hooks = { row = "row" },
                      replace = true,
                    })
                    "#,
                )
                .eval::<()>()
        })
        .expect("redefine with replace");
    host
}

fn replace_as(host: &UiLuaHost, owner: rb_lua::Owner, label: &str, call: &str) {
    host.vm
        .with_root(rb_lua::Root::new(owner, label), || {
            host.lua.load(call).eval::<()>()
        })
        .expect("replace");
}

/// The `text` of a node a hook call answered, or the bare string itself.
fn text_of(value: &mlua::Value) -> String {
    match value {
        mlua::Value::Table(node) => node.get::<String>("text").unwrap_or_default(),
        other => string_of(other),
    }
}

#[test]
fn replacements_stack_by_rank_and_restore_walks_the_stack_down() {
    let host = replaceable_demo_host();
    // The shipped built-in installs itself at the host rank, the way
    // `pickers/model.lua` does; a plugin and the user stand above it.
    replace_as(
        &host,
        rb_lua::Owner::Host,
        "shipped",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          return { text = "host-rank" }
        end)
        "#,
    );
    replace_as(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          return { text = "plugin-rank" }
        end)
        "#,
    );
    replace_as(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          return { text = "user-rank" }
        end)
        "#,
    );
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        let stack = surfaces.replacement_stack("demo");
        let owners: Vec<String> = stack.iter().map(|held| held.owner.key()).collect();
        assert_eq!(owners, ["user", "plugin:foo", "host"], "active first");
    }
    // The active replacement answers; the ones below are its fallback, and
    // the hooks never run while one stands.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "hook",
        r#"
        _ran = false
        rb.ui.hook.set("demo.row", function(vm, ctx)
          _ran = true
          return "hook"
        end)
        "#,
    );
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, nil, 80)"#,
    )
    .unwrap();
    assert_eq!(text_of(&out), "user-rank");
    assert_eq!(
        call(&host, "return _ran").unwrap(),
        mlua::Value::Boolean(false)
    );
    // Each restore takes the top of the stack off: the user's reveals the
    // plugin's, that reveals the shipped built-in, and the last one empties
    // the stack so the hooks draw again.
    for (owner, expected) in [
        (rb_lua::Owner::User, "plugin-rank"),
        (rb_lua::Owner::Plugin("foo".into()), "host-rank"),
        (rb_lua::Owner::Host, "hook"),
    ] {
        let whose = owner.key();
        let restored = host.vm.with_root(rb_lua::Root::new(owner, "restore"), || {
            host.lua
                .load(r#"return rb.ui.restore("demo")"#)
                .eval::<bool>()
        });
        // The host may take any entry down; the others take their own.
        assert!(restored.expect("restore"), "restore by {whose}");
        let out = call(
            &host,
            r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, nil, 80)"#,
        )
        .unwrap();
        assert_eq!(text_of(&out), expected, "after the restore by {whose}");
    }
    assert!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .replacement("demo")
            .is_none(),
        "the stack is empty again"
    );
    let again = call(&host, r#"return rb.ui.restore("demo")"#).unwrap();
    assert_eq!(again, mlua::Value::Boolean(false));
}

#[test]
fn a_replacement_delegates_to_the_next_of_the_stack_through_ctx_default() {
    let host = replaceable_demo_host();
    replace_as(
        &host,
        rb_lua::Owner::Host,
        "shipped",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          return { text = "shipped" }
        end)
        "#,
    );
    replace_as(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          local node = ctx.default()
          node.text = node.text .. ":user"
          return node
        end)
        "#,
    );
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, nil, 80)"#,
    )
    .unwrap();
    assert_eq!(text_of(&out), "shipped:user");
}

#[test]
fn a_bypassed_call_and_a_plain_one_cache_apart() {
    let host = replaceable_demo_host();
    host.lua
        .load(
            r#"
            _replacements, _builtins = 0, 0
            function _builtin(vm, ctx)
              _builtins = _builtins + 1
              return { text = "builtin", rows = {} }
            end
            "#,
        )
        .eval::<()>()
        .expect("builtin");
    replace_as(
        &host,
        rb_lua::Owner::User,
        "replacer",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          _replacements = _replacements + 1
          return { text = "replaced", rows = {} }
        end)
        "#,
    );
    // The same vm and width all along: only the bypass tells the calls
    // apart, so it has to tell their cache entries apart too.
    let hook_call = r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#;
    let out = call(&host, hook_call).unwrap();
    assert_eq!(
        text_of(&out),
        "replaced",
        "the replacement answers a plain call"
    );
    assert_eq!(
        (
            integer_of(&call(&host, "return _replacements").unwrap()),
            integer_of(&call(&host, "return _builtins").unwrap())
        ),
        (1, 0)
    );
    // The plain call again is served from the cache.
    let out = call(&host, hook_call).unwrap();
    assert_eq!(text_of(&out), "replaced");
    assert_eq!(integer_of(&call(&host, "return _replacements").unwrap()), 1);
    // A call under without_replacement draws the built-in: the native card
    // of a surface a replacement hands back. It must not read the plain
    // call's entry.
    let out = crate::surface::without_replacement("demo", || call(&host, hook_call)).unwrap();
    assert_eq!(
        text_of(&out),
        "builtin",
        "the bypassed call drew the built-in"
    );
    assert_eq!(integer_of(&call(&host, "return _builtins").unwrap()), 1);
    // ...and it must not poison the next plain call either: the replacement
    // answers again, from its own entry.
    let out = call(&host, hook_call).unwrap();
    assert_eq!(
        text_of(&out),
        "replaced",
        "the plain call still answers replaced"
    );
    assert_eq!(
        integer_of(&call(&host, "return _replacements").unwrap()),
        1,
        "the replacement's entry survived the bypassed draw"
    );
    assert_eq!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .cache_len_of("demo.row"),
        1,
        "the bypassed draw of an empty chain stored nothing: the built-in \
         alone draws there, uncached"
    );
    // With a hook in the chain the bypassed call caches too — the hooks run
    // with the replacement left out — and the two entries of one vm live
    // side by side.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "hook",
        r#"
        _hooks = 0
        rb.ui.hook.set("demo.row", function(vm, ctx)
          _hooks = _hooks + 1
          return { text = "hook", rows = {} }
        end)
        "#,
    );
    let out = crate::surface::without_replacement("demo", || call(&host, hook_call)).unwrap();
    assert_eq!(
        text_of(&out),
        "hook",
        "the bypassed call ran the hook chain"
    );
    let out = crate::surface::without_replacement("demo", || call(&host, hook_call)).unwrap();
    assert_eq!(text_of(&out), "hook");
    assert_eq!(
        integer_of(&call(&host, "return _hooks").unwrap()),
        1,
        "the bypassed entry is served from the cache"
    );
    let out = call(&host, hook_call).unwrap();
    assert_eq!(
        text_of(&out),
        "replaced",
        "the plain call answers the replacement again"
    );
    assert_eq!(
        integer_of(&call(&host, "return _replacements").unwrap()),
        2,
        "the hook registration moved the generation, so the plain entry was \
         stale — this one is fresh"
    );
    let out = call(&host, hook_call).unwrap();
    assert_eq!(text_of(&out), "replaced");
    assert_eq!(
        integer_of(&call(&host, "return _replacements").unwrap()),
        2,
        "and the fresh plain entry is served from the cache"
    );
    assert_eq!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .cache_len_of("demo.row"),
        3,
        "the bypassed draw and the plain one hold one entry each beside the \
         stale one from before the hook landed"
    );
}

#[test]
fn a_failing_replacement_falls_back_to_the_stack_below_it() {
    let host = replaceable_demo_host();
    replace_as(
        &host,
        rb_lua::Owner::Host,
        "shipped",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          return { text = "shipped" }
        end)
        "#,
    );
    replace_as(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.replace("demo", function(vm, ctx)
          error("user replacement broke")
        end)
        "#,
    );
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, nil, 80)"#,
    )
    .unwrap();
    assert_eq!(text_of(&out), "shipped");
    let toasts = toasts(&host);
    assert!(
        toasts
            .iter()
            .any(|(_, text)| text.contains("user replacement broke")),
        "the failing one is blamed: {toasts:?}"
    );
}

#[test]
fn distinct_error_reports_are_shaped_and_capped() {
    let host = demo_host();
    // Two failures that differ only in digits, then nine that differ in
    // words: the first pair is one shape (one report), the words are nine
    // more, and the cap closes the list after five reports.
    host.lua
        .load(
            r#"
        _n = 0
        _words = { "alpha", "beta", "gamma", "delta", "epsilon",
                   "zeta", "eta", "theta", "iota" }
        _builtin = function(vm, ctx)
          _n = _n + 1
          if _n <= 2 then error("built-in broke at row " .. _n)
          else error("built-in broke: " .. _words[_n - 2]) end
        end
        "#,
        )
        .eval::<()>()
        .unwrap();
    for _ in 0..11 {
        let nil = call(
            &host,
            r#"rb.ui.hook.call("demo.row", "*", { n = _n + 1 }, _builtin, 80)"#,
        )
        .unwrap();
        assert_eq!(nil, mlua::Value::Nil, "every failing built-in draws nil");
    }
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        crate::surface::DISTINCT_REPORTS + 1,
        "five distinct reports and one suppression line: {toasts:?}"
    );
    for toast in &toasts {
        assert!(
            toast.1.contains("the built-in of demo.row")
                || toast.1.contains("further distinct errors"),
            "{}",
            toast.1
        );
    }
    assert!(
        toasts[0].1.contains("at row 1"),
        "the first report names the first failure: {}",
        toasts[0].1
    );
    assert!(
        toasts.iter().all(|t| !t.1.contains("at row 2")),
        "a failure that differs only in digits is the same report"
    );
    assert!(
        toasts[5].1.contains("further distinct errors"),
        "the sixth distinct error closes the reporting: {}",
        toasts[5].1
    );
    // The built-in still draws (never disabled) and everything past the cap
    // stays quiet: eleven failures, six notices.
}

#[test]
fn three_slow_calls_warn_once_and_slowness_never_disables() {
    let host = demo_host();
    host.lua
        .load("rb.opt.ui.hooks = { budget_row_ms = 0 }")
        .eval::<()>()
        .expect("a budget of 0 makes every call over");
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return ctx.default()
        end)
        "#,
    );
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    // A vm that changes every call: an identical one would be served from
    // the cache after the first, and the hook would not run again.
    host.lua
        .load(
            r#"
            for i = 1, 6 do
              rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80)
            end
            "#,
        )
        .eval::<()>()
        .expect("calls");
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        1,
        "one warning per hook per session: {toasts:?}"
    );
    assert_eq!(toasts[0].0, "warn");
    assert!(
        toasts[0].1.starts_with("hook demo.row (user) took ")
            && toasts[0].1.ends_with("budget 0 ms"),
        "{}",
        toasts[0].1
    );
    let values = call_multi(
        &host,
        r#"local r = rb.ui.hook.list()[1]
           return r.disabled, r.calls, r.over_budget"#,
    )
    .unwrap();
    assert_eq!(
        values[0],
        mlua::Value::Boolean(false),
        "slowness never disables"
    );
    assert_eq!(integer_of(&values[1]), 6);
    assert_eq!(integer_of(&values[2]), 6);
}

#[test]
fn a_re_set_keeps_the_slots_warning_but_resets_its_failures() {
    let host = demo_host();
    host.lua
        .load("rb.opt.ui.hooks = { budget_row_ms = 0 }")
        .eval::<()>()
        .expect("a budget of 0 makes every call over");
    let slow = r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return ctx.default()
        end)
        "#;
    set_hook(&host, rb_lua::Owner::User, "user", slow);
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    call(
        &host,
        r#"for i = 1, 6 do rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80) end"#,
    )
    .unwrap();
    assert_eq!(toasts(&host).len(), 1, "warned once");
    // Re-setting the same hook must not hand it a fresh warning budget.
    set_hook(&host, rb_lua::Owner::User, "user", slow);
    call(
        &host,
        r#"for i = 10, 15 do rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80) end"#,
    )
    .unwrap();
    assert_eq!(
        toasts(&host).len(),
        0,
        "the warning stays said across a re-set"
    );
    // Three errors in a row disable the hook...
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"rb.ui.hook.set("demo.row", function(vm, ctx) error("boom") end)"#,
    );
    call(
        &host,
        r#"for i = 20, 22 do rb.ui.hook.call("demo.row", "*", { n = i }, _builtin, 80) end"#,
    )
    .unwrap();
    let toasts = toasts(&host);
    assert_eq!(toasts.len(), 1, "one report of the failure: {toasts:?}");
    assert_eq!(
        call(&host, r#"return rb.ui.hook.list()[1].disabled"#).unwrap(),
        mlua::Value::Boolean(true),
        "three failures disabled the hook"
    );
    // ...and a re-set with a new function un-disables it: the fresh
    // function starts with a clean failure count.
    set_hook(&host, rb_lua::Owner::User, "user", slow);
    assert_eq!(
        call(&host, r#"return rb.ui.hook.list()[1].disabled"#).unwrap(),
        mlua::Value::Boolean(false),
        "the replacement hook runs again"
    );
    let drew = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 30 }, _builtin, 80).text"#,
    )
    .unwrap();
    assert_eq!(
        string_of(&drew),
        "builtin16",
        "the re-set hook drew: twelve calls and three fallbacks reached the built-in before it"
    );
}

#[test]
fn a_stale_version_and_an_unknown_hook_are_load_errors() {
    let host = demo_host();
    let error = host
        .vm
        .with_root(rb_lua::Root::new(rb_lua::Owner::User, "user"), || {
            host.lua
                .load(r#"rb.ui.hook.set("demo.card", function() end, { version = 1 })"#)
                .eval::<()>()
        })
        .expect_err("a stale version is a load error");
    assert!(
        error.to_string().contains("declares version 1")
            && error.to_string().contains("at version 2"),
        "{error}"
    );
    let error = host
        .vm
        .with_root(rb_lua::Root::new(rb_lua::Owner::User, "user"), || {
            host.lua
                .load(r#"rb.ui.hook.set("demo.roww", function() end)"#)
                .eval::<()>()
        })
        .expect_err("an unknown hook is a load error");
    assert!(
        error
            .to_string()
            .contains("unknown hook \"demo.roww\" (did you mean \"demo.row\"?)"),
        "{error}"
    );
    let error = host
        .vm
        .with_root(rb_lua::Root::new(rb_lua::Owner::User, "user"), || {
            host.lua
                .load(r#"rb.ui.hook.set("demo.card", function() end, { key = "cat" })"#)
                .eval::<()>()
        })
        .expect_err("a key the surface did not declare");
    assert!(error.to_string().contains("bad key \"cat\""), "{error}");
    // None of them landed.
    assert_eq!(
        integer_of(&call(&host, "return #rb.ui.hook.list()").unwrap()),
        0
    );
}

#[test]
fn del_takes_the_callers_hooks_and_the_generation_moves() {
    let host = demo_host();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"rb.ui.hook.set("demo.row", function(vm, ctx) return "u" end)"#,
    );
    let before = integer_of(&call(&host, "return rb.ui.hook.generation()").unwrap());
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        local removed = rb.ui.hook.del("demo.row")
        assert(removed == 1, removed)
        "#,
    );
    let after = integer_of(&call(&host, "return rb.ui.hook.generation()").unwrap());
    assert_ne!(before, after, "a del moves the generation");
    assert_eq!(
        integer_of(&call(&host, "return #rb.ui.hook.list()").unwrap()),
        0
    );
}

#[test]
fn a_replacement_takes_the_surface_and_restore_brings_the_builtin_back() {
    let host = demo_host();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    host.vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::Plugin("foo".into()), "plugin"),
            || {
                // The surface does not allow a replacement yet.
                host.lua
                    .load(r#"rb.ui.replace("demo", { show = function(vm, ctx) return {} end })"#)
                    .eval::<()>()
            },
        )
        .expect_err("demo does not allow a replacement");
    assert!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .replacement("demo")
            .is_none(),
        "the refused replacement left nothing"
    );
    // Redefine with replace = true (the host owns the definition).
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                    rb.ui.surface.define("demo", {
                      version = 3,
                      groups = { "part" },
                      option = {},
                      hooks = { row = "row" },
                      replace = true,
                    })
                    "#,
                )
                .eval::<()>()
        })
        .expect("redefine");
    host.vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::Plugin("foo".into()), "plugin"),
            || {
                host.lua
                    .load(
                        r#"
                        rb.ui.replace("demo", {
                          show = function(vm, ctx)
                            return { text = "replaced", width = ctx.width }
                          end,
                        })
                        "#,
                    )
                    .eval::<()>()
            },
        )
        .expect("replace");
    {
        let surfaces = host.registries.surfaces.lock().unwrap();
        let replacement = surfaces.replacement("demo").expect("installed");
        assert_eq!(replacement.owner.key(), "plugin:foo");
    }
    // While the replacement stands, it answers every call of the surface:
    // the hooks do not run and the built-in is its `default`.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        _ran = false
        rb.ui.hook.set("demo.row", function(vm, ctx)
          _ran = true
          return "hook"
        end)
        "#,
    );
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "replaced");
    assert_eq!(integer_of(&out.get("width").unwrap()), 80);
    assert_eq!(
        out.get::<String>("src").unwrap(),
        "demo (plugin:foo)",
        "the replacement is tagged with the surface's identity"
    );
    assert_eq!(
        call(&host, "return _ran").unwrap(),
        mlua::Value::Boolean(false),
        "the hooks of the replaced surface did not run"
    );
    let restored = call(&host, r#"return rb.ui.restore("demo")"#).unwrap();
    assert_eq!(restored, mlua::Value::Boolean(true));
    assert!(
        host.registries
            .surfaces
            .lock()
            .unwrap()
            .replacement("demo")
            .is_none(),
        "restore took it down"
    );
    let back = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(
        string_of(&back),
        "hook",
        "restore brought the hooks back in front of the built-in"
    );
    let again = call(&host, r#"return rb.ui.restore("demo")"#).unwrap();
    assert_eq!(again, mlua::Value::Boolean(false));
}

#[test]
fn a_looping_builtin_is_stopped_by_the_ceiling_on_both_paths() {
    let host = demo_host_with_budget(UiLuaBudget {
        hook_row_ms: 40,
        hook_card_ms: 80,
        ..UiLuaBudget::default()
    });
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx)
          while true do end
        end
        "#,
        )
        .eval::<()>()
        .unwrap();
    // No hooks: the built-in is the whole chain, on the fast path.
    let nil = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(
        nil,
        mlua::Value::Nil,
        "a built-in that hit its ceiling draws nothing"
    );
    let reported = toasts(&host);
    assert_eq!(reported.len(), 1, "reported once: {reported:?}");
    assert!(
        reported[0].1.contains("the built-in of demo.row"),
        "{}",
        reported[0].1
    );
    assert!(
        reported[0].1.contains("render budget exceeded"),
        "{}",
        reported[0].1
    );
    // The same error again is not reported again: the drain above emptied
    // what was said, and the repeat says nothing new.
    let nil = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 2 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(nil, mlua::Value::Nil);
    assert!(toasts(&host).is_empty(), "one report per distinct error");

    // The slow path: a hook over the looping built-in. The hook spends
    // some of its budget first, so the ceiling that passes is clearly its
    // own: a deadline belongs to the frame whose ceiling passed, and while
    // the hook waits on `default` its deadline is the earliest one live.
    // The loop is still stopped, the surface still draws nothing, and the
    // report names the hook — the slow hook, not the built-in it waited on.
    let host = demo_host_with_budget(UiLuaBudget {
        hook_row_ms: 40,
        hook_card_ms: 80,
        ..UiLuaBudget::default()
    });
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx)
          while true do end
        end
        "#,
        )
        .eval::<()>()
        .unwrap();
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          -- Wall time, not `os.clock`: that is the process's CPU time, which
          -- the parallel test threads advance too, and the spin would end at
          -- once, leaving the budget no margin to tell the hook's deadline
          -- from the built-in's.
          local until_ = rb.ui.monotonic_ms() + 20
          while rb.ui.monotonic_ms() < until_ do end
          return ctx.default()
        end)
        "#,
    );
    let nil = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(nil, mlua::Value::Nil);
    let rows = call(
        &host,
        r#"
        for _, row in ipairs(rb.ui.hook.list()) do
          return tostring(row.disabled) .. "/" .. tostring(row.last_error)
        end
        "#,
    )
    .unwrap();
    assert_eq!(
        string_of(&rows),
        "false/render budget exceeded",
        "the hook owns the deadline that passed while it waited"
    );
    let reported = toasts(&host);
    assert_eq!(reported.len(), 1, "reported once: {reported:?}");
    assert!(reported[0].1.contains("hook demo.row"), "{}", reported[0].1);
    assert!(
        reported[0].1.contains("render budget exceeded"),
        "{}",
        reported[0].1
    );
}

#[test]
fn a_deadline_fired_inside_an_inner_frame_blames_the_frame_whose_it_was() {
    let host = demo_host_with_budget(UiLuaBudget {
        hook_row_ms: 200,
        hook_card_ms: 400,
        ..UiLuaBudget::default()
    });
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    host.lua
        .load(
            r#"
        _builtin = function(vm, ctx) return { text = "b", rows = {} } end
        "#,
        )
        .eval::<()>()
        .unwrap();
    // The user hook outranks the plugin's, so it runs first and waits on
    // it: the outer frame spends a quarter of its ceiling, then the inner
    // one loops. Deadlines nest earliest-wins, so the error is raised
    // inside the inner frame — which still had most of its own ceiling
    // left — while the ceiling that actually passed is the outer hook's.
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          -- Wall time, not `os.clock`: that is the process's CPU time, which
          -- the parallel test threads advance too, and the spin would end at
          -- once, leaving the budget no margin to tell the hook's deadline
          -- from the built-in's.
          local until_ = rb.ui.monotonic_ms() + 25
          while rb.ui.monotonic_ms() < until_ do end
          return ctx.default()
        end)
        "#,
    );
    set_hook(
        &host,
        rb_lua::Owner::Plugin("foo".into()),
        "plugin",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          while true do end
        end)
        "#,
    );
    let out = call(
        &host,
        r#"return rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(out, mlua::Value::Nil, "the failed chain draws nothing");
    // The outer hook is the one whose ceiling passed: it takes the error.
    // The inner hook only had the error unwound through it — it ran a
    // plain call, with no error of its own to be disabled for.
    let values = call_multi(
        &host,
        r#"
        local rows = {}
        for _, row in ipairs(rb.ui.hook.list()) do
          rows[row.owner] = row
        end
        return rows["user"].last_error, rows["plugin:foo"].last_error
        "#,
    )
    .unwrap();
    assert_eq!(
        string_of(&values[0]),
        "render budget exceeded",
        "the outer hook owns the deadline that passed"
    );
    assert_eq!(
        values[1],
        mlua::Value::Nil,
        "the inner hook the error fired inside is not blamed"
    );
}

#[test]
fn a_failing_builtin_is_reported_under_the_surface_and_never_disabled() {
    let host = demo_host();
    host.lua
        .load(
            r#"
        _n = 0
        _builtin = function(vm, ctx)
          _n = _n + 1
          if _n == 1 then error("built-in broke") end
          if _n == 2 then error("built-in broke differently") end
          return { text = "ok", rows = {} }
        end
        "#,
        )
        .eval::<()>()
        .unwrap();
    // No hooks: the built-in is the whole chain.
    let nil = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(nil, mlua::Value::Nil, "a failed built-in draws nothing");
    let nil = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 2 }, _builtin, 80)"#,
    )
    .unwrap();
    assert_eq!(nil, mlua::Value::Nil);
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        2,
        "one report per distinct error, the repeat reported once: {toasts:?}"
    );
    assert!(
        toasts[0].1.contains("the built-in of demo.row"),
        "{}",
        toasts[0].1
    );
    assert!(
        toasts[0].1.ends_with("built-in broke. Nothing drawn."),
        "{}",
        toasts[0].1
    );
    assert!(
        toasts[1].1.contains("built-in broke differently"),
        "{}",
        toasts[1].1
    );
    // A failed built-in is never disabled: the third call draws.
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 3 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "ok");
}

#[test]
fn a_failing_replacement_falls_back_to_the_hooks_it_replaced() {
    let host = demo_host();
    host.registries
        .plugin_roots
        .lock()
        .unwrap()
        .insert("foo".into(), PluginRootKind::User);
    // The surface must allow a replacement, and a user hook stands on it.
    host.vm
        .with_root(rb_lua::Root::host("surface test"), || {
            host.lua
                .load(
                    r#"
                    rb.ui.surface.define("demo", {
                      version = 2,
                      groups = { "part" },
                      option = {},
                      hooks = { row = "row" },
                      replace = true,
                    })
                    "#,
                )
                .eval::<()>()
        })
        .expect("redefine with replace");
    set_hook(
        &host,
        rb_lua::Owner::User,
        "user",
        r#"
        rb.ui.hook.set("demo.row", function(vm, ctx)
          return { text = "hook:" .. ctx.hook, rows = {} }
        end)
        "#,
    );
    host.lua.load(BUILTIN_COUNTER).eval::<()>().unwrap();
    // A failing replacement does not take the surface down with it: the
    // hooks it replaced draw, and the caller sees a node, not an error.
    host.vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::Plugin("foo".into()), "plugin"),
            || {
                host.lua
                    .load(
                        r#"
                        rb.ui.replace("demo", {
                          show = function(vm, ctx) error("replacement broke") end,
                        })
                        "#,
                    )
                    .eval::<()>()
            },
        )
        .expect("replace");
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 1 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(
        out.get::<String>("text").unwrap(),
        "hook:demo.row",
        "the failure falls back to the chain it replaced, which sees ctx.hook"
    );
    let toasts = toasts(&host);
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(
        toasts[0].1.contains("(plugin:foo)")
            && toasts[0].1.ends_with("replacement broke. Built-in shown."),
        "the replacement is blamed: {}",
        toasts[0].1
    );
    // A replacement that runs sees the hook it answers for in ctx.hook.
    host.vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::Plugin("foo".into()), "plugin"),
            || {
                host.lua
                    .load(
                        r#"
                        rb.ui.replace("demo", {
                          show = function(vm, ctx)
                            return { text = "r:" .. ctx.hook, rows = {} }
                          end,
                        })
                        "#,
                    )
                    .eval::<()>()
            },
        )
        .expect("replace");
    let out = call(
        &host,
        r#"rb.ui.hook.call("demo.row", "*", { n = 2 }, _builtin, 80)"#,
    )
    .unwrap();
    let mlua::Value::Table(out) = out else {
        panic!("{out:?}")
    };
    assert_eq!(out.get::<String>("text").unwrap(), "r:demo.row");
}

#[test]
fn surface_opt_reads_options_and_runs_functions_with_a_fallback() {
    let host = demo_host();
    // A surface a definition declares and no file backs: the declared
    // defaults are its whole option table, and nothing can patch it.
    host.lua
        .load(
            r#"
            rb.ui.surface.define("tool", {
              version = 1,
              option = { label = "default" },
              hooks = {},
            })
            "#,
        )
        .eval::<()>()
        .expect("define tool");
    assert_eq!(
        string_of(&call(&host, r#"return rb.ui.surface.opt("tool", "label", {})"#).unwrap()),
        "default",
        "the declared default of a definition-backed surface"
    );
    assert_eq!(
        call(&host, r#"return rb.ui.surface.opt("tool", "missing", {})"#).unwrap(),
        mlua::Value::Nil,
        "a key nobody declared is nil"
    );
    // A surface a spec file backs and nothing defines: the file's defaults,
    // the user's patches over them, no definition needed. A function in
    // place of the declared type runs through the wrapper, cached on the vm.
    assert_eq!(
        call(
            &host,
            r#"return rb.ui.surface.opt("spinner", "interval_ms", {})"#
        )
        .unwrap(),
        mlua::Value::Integer(100),
        "the spec file's default, straight from runtime/ui/options/spinner.json"
    );
    host.lua
        .load(
            r#"
            _n = 0
            rb.opt.ui.spinner = {
              interval_ms = function(vm) _n = _n + 1; return 50 + _n end,
            }
            "#,
        )
        .eval::<()>()
        .expect("function option");
    assert_eq!(
        call(
            &host,
            r#"return rb.ui.surface.opt("spinner", "interval_ms", {})"#
        )
        .unwrap(),
        mlua::Value::Integer(51)
    );
    assert_eq!(
        call(
            &host,
            r#"return rb.ui.surface.opt("spinner", "interval_ms", {})"#
        )
        .unwrap(),
        mlua::Value::Integer(51),
        "the same vm is served from the cache: the function ran once"
    );
    assert_eq!(integer_of(&call(&host, r#"return _n"#).unwrap()), 1);
    assert_eq!(
        call(
            &host,
            r#"return rb.ui.surface.opt("spinner", "interval_ms", { tick = 1 })"#
        )
        .unwrap(),
        mlua::Value::Integer(52),
        "a changed vm runs the function again"
    );
    // An error falls back to the file's default, reported once.
    host.lua
        .load(
            r#"
            rb.opt.ui.spinner = {
              interval_ms = function(vm) error("option broke") end,
            }
            "#,
        )
        .eval::<()>()
        .expect("failing option");
    assert_eq!(
        call(
            &host,
            r#"return rb.ui.surface.opt("spinner", "interval_ms", {})"#
        )
        .unwrap(),
        mlua::Value::Integer(100),
        "a failing function option falls back to the spec default"
    );
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        1,
        "the option error is reported once: {toasts:?}"
    );
    assert!(
        toasts[0].1.contains("spinner.opt.interval_ms"),
        "{}",
        toasts[0].1
    );
    // An unknown surface is an error that names the ones standing.
    let error =
        call(&host, r#"return rb.ui.surface.opt("nope", "x", {})"#).expect_err("unknown surface");
    assert!(
        error.to_string().contains("unknown surface \"nope\"")
            && error.to_string().contains("demo")
            && error.to_string().contains("spinner"),
        "{error}"
    );
}

#[test]
fn surface_opt_runs_functions_nested_in_a_table_option() {
    let host = demo_host();
    // A demo surface whose declared default is a map answers it whole: the
    // definition's table is its whole option table, nothing patches it.
    host.lua
        .load(
            r#"
            rb.ui.surface.define("words", {
              version = 1,
              option = { labels = { first = "One", second = "Two" } },
              hooks = {},
            })
            "#,
        )
        .eval::<()>()
        .expect("define words");
    assert_eq!(
        string_of(
            &call(
                &host,
                r#"
                local labels = rb.ui.surface.opt("words", "labels", {})
                return labels.first .. "|" .. labels.second
                "#
            )
            .unwrap()
        ),
        "One|Two",
        "a demo surface's declared map default reads back whole"
    );
    // A map option a spec file backs may hold functions nested under its
    // entries: each one runs through the wrapper like the option's own
    // function, with the file's default at its path as its built-in, and
    // the entries nobody replaced stand.
    host.lua
        .load(
            r#"
            _runs, _seen = 0, nil
            rb.opt.ui.picker = {
              titles = { model = function(vm)
                _runs = _runs + 1
                _seen = vm.id
                return "Mine:" .. vm.id
              end },
              columns = { model = function(vm) return { "provider", "model" } end },
            }
            "#,
        )
        .eval::<()>()
        .expect("nested option functions");
    assert_eq!(
        string_of(
            &call(
                &host,
                r#"
                local titles = rb.ui.surface.opt("picker", "titles", { id = "model" })
                local columns = rb.ui.surface.opt("picker", "columns", { id = "model" })
                return titles.model .. "|" .. titles.session .. "|" .. titles.provider
                    .. "|" .. table.concat(columns.model, ",")
                    .. "|" .. table.concat(columns.provider, ",")
                "#
            )
            .unwrap()
        ),
        "Mine:model|Sessions|Providers|provider,model|name,auth,models",
        "the nested functions took effect and the other entries stand"
    );
    assert_eq!(
        string_of(&call(&host, r#"return _seen"#).unwrap()),
        "model",
        "the vm of the call reaches the nested function"
    );
    assert_eq!(
        string_of(
            &call(
                &host,
                r#"return rb.ui.surface.opt("picker", "titles", { id = "model" }).model"#
            )
            .unwrap()
        ),
        "Mine:model"
    );
    assert_eq!(
        integer_of(&call(&host, r#"return _runs"#).unwrap()),
        1,
        "the same vm is served from the cache: the function ran once"
    );
    // A nested function that fails yields the file's default for its entry
    // and never raises; the other options still resolve.
    host.lua
        .load(
            r#"
            rb.opt.ui.picker = {
              titles = { model = function() error("nested option broke") end },
              columns = { model = function(vm) return { "model" } end },
            }
            "#,
        )
        .eval::<()>()
        .expect("failing nested option function");
    assert_eq!(
        string_of(
            &call(
                &host,
                r#"
                local titles = rb.ui.surface.opt("picker", "titles", { id = "model" })
                local columns = rb.ui.surface.opt("picker", "columns", { id = "model" })
                return titles.model .. "|" .. titles.session .. "|" .. table.concat(columns.model, ",")
                "#
            )
            .unwrap()
        ),
        "Models|Sessions|model",
        "the failing entry falls back to the file's default at its path"
    );
    let toasts = toasts(&host);
    assert_eq!(
        toasts.len(),
        1,
        "the nested option error is reported once: {toasts:?}"
    );
    assert!(
        toasts[0].1.contains("picker.opt.titles.model"),
        "{}",
        toasts[0].1
    );
}

#[test]
fn surface_get_and_list_report_what_was_defined() {
    let host = demo_host();
    let values = call_multi(
        &host,
        r#"
        local spec = rb.ui.surface.get("demo")
        local ids = rb.ui.surface.list()
        return spec.version, spec.owner, #spec.groups, spec.groups[1],
               spec.option.prefix, spec.hooks.card.class,
               spec.hooks.card.keys[1], spec.hooks.row.class, spec.replace,
               ids[1], #ids
        "#,
    )
    .unwrap();
    assert_eq!(integer_of(&values[0]), 2);
    assert_eq!(string_of(&values[1]), "host");
    assert_eq!(integer_of(&values[2]), 1);
    assert_eq!(string_of(&values[3]), "part");
    assert_eq!(string_of(&values[4]), "P");
    assert_eq!(string_of(&values[5]), "card");
    assert_eq!(string_of(&values[6]), "shell");
    assert_eq!(string_of(&values[7]), "row");
    assert_eq!(values[8], mlua::Value::Boolean(false));
    // The built-in `agents`, `approval` and `autocomplete` surfaces are
    // defined before anything a test adds, and `list` reports all of them.
    assert_eq!(string_of(&values[9]), "agents");
    assert_eq!(integer_of(&values[10]), 4);
    assert_eq!(
        call(&host, "return rb.ui.surface.get(\"nope\")").unwrap(),
        mlua::Value::Nil
    );
    // The `option` table of a get is a copy: writing to it changes no other
    // caller and not the stored defaults.
    let later = call(
        &host,
        r#"
        local spec = rb.ui.surface.get("demo")
        spec.option.prefix = "X"
        return rb.ui.surface.get("demo").option.prefix
        "#,
    )
    .unwrap();
    assert_eq!(
        string_of(&later),
        "P",
        "the second get sees the stored defaults"
    );
}
