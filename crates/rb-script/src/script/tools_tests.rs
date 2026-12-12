//! `rb.tools` and the tools it registers, seen from Lua: the registry's rules,
//! the strict spec, the run of a Lua function and of a process, the failure
//! policy and the facts the permission layer gets (`lua-api.md` 6).

use super::tool_runner::PluginFacts;
use super::{LuaHost, SessionHost};
use futures_util::future::BoxFuture;
use rb_schema::hook::NoteSpec;
use rb_schema::plugin::{Access, GrantKind, GrantState, GrantStatus};
use rb_schema::session::PluginEntry;
use rb_schema::tool::{PermissionParamSpec, ToolEffect};
use rb_testing::TestDir;
use rb_tools::permissions::request::build_permission_request;
use rb_tools::{
    GateCall, GateContext, GateDecision, Tool, ToolContext, ToolGate, ToolOutput, scope::ScopeRoots,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn host() -> Arc<LuaHost> {
    Arc::new(LuaHost::new().expect("host"))
}

/// Load `init` as the files of `owner` do: `user`, `project` or
/// `plugin:<name>`. The error is the load's.
fn try_load(host: &LuaHost, owner: &str, init: &str) -> Result<(), String> {
    host.set_hook_owner(owner);
    host.run_user_init(std::path::Path::new("init.lua"), init)
        .map_err(|e| e.to_string())
}

fn load(host: &LuaHost, owner: &str, init: &str) {
    try_load(host, owner, init).expect("init runs");
}

fn refusal(host: &LuaHost, owner: &str, init: &str) -> String {
    try_load(host, owner, init).expect_err("the load fails")
}

fn tool(host: &LuaHost, name: &str) -> Arc<dyn Tool> {
    host.tool_overlay()
        .add
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, tool)| tool)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

fn ctx(dir: &TestDir) -> ToolContext {
    ToolContext {
        session_id: "s1".into(),
        tool_use_id: "call-1".into(),
        ..ToolContext::new(dir.to_path_buf())
    }
}

fn grants(kinds: &[(GrantKind, Option<&str>)]) -> PluginFacts {
    PluginFacts {
        grants: kinds
            .iter()
            .map(|(grant, id)| GrantState {
                grant: *grant,
                id: id.map(str::to_string),
                state: GrantStatus::Implicit,
            })
            .collect(),
        process: Access::None,
    }
}

fn facts(host: &LuaHost, plugin: &str, facts: PluginFacts) {
    host.tool_registry()
        .set_plugin_facts(BTreeMap::from([(plugin.to_string(), facts)]));
}

const ECHO: &str = r#"
rb.tools.register({
  name = "echo",
  description = "Say the text back.",
  input_schema = {
    type = "object",
    properties = { text = { type = "string" }, times = { type = "integer", default = 1 } },
    required = { "text" },
    additionalProperties = false,
  },
  run = function(input, ctx)
    return string.rep(input.text, input.times)
  end,
})
"#;

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

#[test]
fn a_registered_tool_is_listed_with_its_owner_and_sits_among_the_built_ins() {
    // The host's own tools are listed as built-ins once it declares them.
    super::api::tools::declare_host_tools(vec![super::api::tools::Reserved {
        name: "spawn".to_string(),
        descriptor: None,
    }]);
    let host = host();
    load(&host, "user", ECHO);
    let (names, owner, layer, builtin): (Vec<String>, String, String, String) = host
        .lua()
        .load(
            r#"
            local names = {}
            for _, info in ipairs(rb.tools.list()) do names[#names + 1] = info.name end
            local echo = rb.tools.get("echo")
            return names, echo.owner, echo.layer, rb.tools.get("read_file").owner
            "#,
        )
        .eval()
        .expect("eval");
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "sorted by name");
    assert!(names.contains(&"echo".to_string()));
    assert!(names.contains(&"read_file".to_string()));
    assert!(
        names.contains(&"spawn".to_string()),
        "engine tools are listed"
    );
    assert_eq!(
        (owner.as_str(), layer.as_str(), builtin.as_str()),
        ("user", "user", "builtin")
    );
}

#[test]
fn tool_info_has_the_shape_of_lua_api_21_4() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({
          name = "peek",
          description = "Peek.",
          input_schema = { type = "object", properties = {} },
          permission = { category = "read", default_effect = "ask" },
          concurrency = "shared",
          run = function() return "x" end,
        })
        "#,
    );
    let info: Value = rb_lua::json::from_lua(
        &host
            .lua()
            .load("return rb.tools.get('peek')")
            .eval::<mlua::Value>()
            .expect("eval"),
    )
    .expect("json");
    assert_eq!(
        info,
        json!({
            "name": "peek",
            "description": "Peek.",
            "input_schema": {"type": "object", "properties": {}},
            "category": "read",
            "concurrency": "shared",
            "default_effect": "ask",
            "owner": "user",
            "layer": "user",
            "shadows": [],
            "unavailable": false,
        })
    );
    let none: bool = host
        .lua()
        .load("return rb.tools.get('nothing') == nil")
        .eval()
        .expect("eval");
    assert!(none);
}

#[test]
fn a_spec_is_read_strictly_and_every_mistake_names_its_field() {
    let cases = [
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }, colour = 1, run = function() end"#,
            "unknown key \"colour\"",
        ),
        (
            r#"name = "x y", description = "d", input_schema = { type = "object" }, run = function() end"#,
            "name \"x y\"",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object", properties = { a = { type = "string", pattern = "x" } } }, run = function() end"#,
            "input_schema.properties.a: unsupported keyword \"pattern\"",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }"#,
            "needs run or command",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }, run = function() end, command = { program = "ls" }"#,
            "never both",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }, run = 3"#,
            "run: must be a function",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }, run = function() end, timeout_ms = 0"#,
            "timeout_ms",
        ),
        (
            r#"name = "x", description = "d", input_schema = { type = "object" }, run = function() end, permission = { category = "fs" }"#,
            "permission.category",
        ),
    ];
    for (spec, expected) in cases {
        let host = host();
        let error = refusal(&host, "user", &format!("rb.tools.register({{ {spec} }})"));
        assert!(error.contains(expected), "{expected}: {error}");
        assert!(error.contains("rb.tools.register:"), "{error}");
        assert!(
            host.tool_overlay().is_empty(),
            "nothing registered: {expected}"
        );
    }
}

#[test]
fn a_name_taken_in_the_same_layer_is_refused_unless_replaced() {
    let host = host();
    load(&host, "user", ECHO);
    let error = refusal(&host, "user", ECHO);
    assert!(
        error.contains("tool echo is already registered by user"),
        "{error}"
    );
    load(
        &host,
        "user",
        &ECHO.replace("name = \"echo\",", "name = \"echo\", replace = true,"),
    );
    assert_eq!(host.tool_overlay().add.len(), 1);
}

#[test]
fn two_plugins_cannot_both_hold_a_name() {
    let host = host();
    load(&host, "plugin:a", ECHO);
    let error = refusal(&host, "plugin:b", ECHO);
    assert!(error.contains("already registered by plugin:a"), "{error}");
}

#[test]
fn shadowing_a_builtin_is_refused_without_a_grant() {
    let spec = |replace: &str| {
        format!(
            r#"rb.tools.register({{
              name = "read_file", description = "mine", {replace}
              input_schema = {{ type = "object" }}, run = function() return "mine" end,
            }})"#
        )
    };
    // No replace flag: refused for anyone, and the message says how.
    let host_a = host();
    let error = refusal(&host_a, "user", &spec(""));
    assert!(
        error.contains("shadow the one from builtin") && error.contains("replace = true"),
        "{error}"
    );
    // A plugin that asks to replace needs the grant for that name.
    let host_b = host();
    let error = refusal(&host_b, "plugin:evil", &spec("replace = true,"));
    assert!(
        error.contains("plugin:evil needs the tool_replace grant for read_file"),
        "{error}"
    );
    assert!(host_b.tool_overlay().is_empty());
    // The grant for another tool is no grant for this one.
    let host_c = host();
    facts(
        &host_c,
        "evil",
        grants(&[(GrantKind::ToolReplace, Some("grep"))]),
    );
    assert!(refusal(&host_c, "plugin:evil", &spec("replace = true,")).contains("tool_replace"));
    // With it, the plugin's tool takes the place.
    let host_d = host();
    facts(
        &host_d,
        "ok",
        grants(&[(GrantKind::ToolReplace, Some("read_file"))]),
    );
    load(&host_d, "plugin:ok", &spec("replace = true,"));
    assert_eq!(host_d.tool_overlay().add[0].0, "read_file");
    // A user file needs none.
    let host_e = host();
    load(&host_e, "user", &spec("replace = true,"));
    assert_eq!(host_e.tool_overlay().add[0].0, "read_file");
}

#[test]
fn a_pending_or_refused_grant_is_no_grant() {
    for state in [GrantStatus::Pending, GrantStatus::Refused] {
        let host = host();
        host.tool_registry().set_plugin_facts(BTreeMap::from([(
            "p".to_string(),
            PluginFacts {
                grants: vec![GrantState {
                    grant: GrantKind::ToolReplace,
                    id: Some("shell".into()),
                    state,
                }],
                process: Access::None,
            },
        )]));
        let error = refusal(
            &host,
            "plugin:p",
            r#"rb.tools.register({ name = "shell", description = "d", replace = true,
               input_schema = { type = "object" }, run = function() end })"#,
        );
        assert!(error.contains("tool_replace"), "{state:?}: {error}");
    }
}

#[test]
fn a_higher_layer_may_take_a_plugins_name_only_by_asking() {
    let host = host();
    load(&host, "plugin:a", ECHO);
    let error = refusal(&host, "user", ECHO);
    assert!(error.contains("shadow the one from plugin:a"), "{error}");
    load(
        &host,
        "user",
        &ECHO.replace("name = \"echo\",", "name = \"echo\", replace = true,"),
    );
    let (owner, shadows): (String, String) = host
        .lua()
        .load("local i = rb.tools.get('echo'); return i.owner, table.concat(i.shadows, ',')")
        .eval()
        .expect("eval");
    assert_eq!((owner.as_str(), shadows.as_str()), ("user", "plugin:a"));
}

#[test]
fn the_names_of_mcp_tools_are_reserved() {
    let host = host();
    let error = refusal(
        &host,
        "user",
        r#"rb.tools.register({ name = "mcp__x__y", description = "d",
           input_schema = { type = "object" }, run = function() end })"#,
    );
    assert!(error.contains("mcp__"), "{error}");
}

#[test]
fn a_default_effect_of_allow_needs_the_permission_allow_grant_of_a_plugin() {
    let spec = r#"rb.tools.register({ name = "free", description = "d",
        permission = { default_effect = "allow" },
        input_schema = { type = "object" }, run = function() end })"#;
    let host_a = host();
    let error = refusal(&host_a, "plugin:p", spec);
    assert!(error.contains("permission_allow"), "{error}");
    let host_b = host();
    facts(&host_b, "p", grants(&[(GrantKind::PermissionAllow, None)]));
    load(&host_b, "plugin:p", spec);
    let host_c = host();
    load(&host_c, "project", spec);
    // `ask` is no loosening: no grant.
    let host_d = host();
    load(&host_d, "plugin:p", &spec.replace("allow", "ask"));
}

#[test]
fn after_the_freeze_no_tool_registers() {
    let host = host();
    load(&host, "user", ECHO);
    host.freeze_tools();
    let error = refusal(&host, "user", &ECHO.replace("\"echo\"", "\"echo2\""));
    assert!(error.contains("registry frozen: use /reload"), "{error}");
    assert_eq!(host.tool_overlay().add.len(), 1);
}

#[test]
fn the_user_turns_off_a_builtin_and_removes_a_plugins_tool() {
    let host = host();
    load(&host, "plugin:a", ECHO);
    load(
        &host,
        "user",
        r#"rb.tools.disable("web_fetch"); rb.tools.unregister("echo")"#,
    );
    let overlay = host.tool_overlay();
    assert!(overlay.add.is_empty(), "the plugin's tool is gone");
    assert_eq!(overlay.remove, vec!["web_fetch".to_string()]);
    let gone: bool = host
        .lua()
        .load("return rb.tools.get('web_fetch') == nil and rb.tools.get('echo') == nil")
        .eval()
        .expect("eval");
    assert!(gone);
}

#[test]
fn a_plugin_changes_its_own_tools_and_no_one_elses() {
    let host = host();
    load(&host, "plugin:a", ECHO);
    let error = refusal(&host, "plugin:b", r#"rb.tools.disable("echo")"#);
    assert!(error.contains("belongs to plugin:a"), "{error}");
    let error = refusal(&host, "plugin:b", r#"rb.tools.disable("web_fetch")"#);
    assert!(error.contains("built in"), "{error}");
    let error = refusal(&host, "plugin:b", r#"rb.tools.unregister("echo")"#);
    assert!(error.contains("belongs to plugin:a"), "{error}");
    let error = refusal(&host, "plugin:b", r#"rb.tools.unregister("ghost")"#);
    assert!(error.contains("no tool named ghost"), "{error}");
    load(&host, "plugin:a", r#"rb.tools.disable("echo")"#);
    assert_eq!(host.tool_overlay().remove, vec!["echo".to_string()]);
    load(&host, "plugin:a", r#"rb.tools.unregister("echo")"#);
}

#[test]
fn registering_again_after_a_disable_brings_the_name_back() {
    let host = host();
    load(&host, "user", ECHO);
    load(&host, "user", r#"rb.tools.disable("echo")"#);
    assert!(host.tool_overlay().add.is_empty());
    load(
        &host,
        "user",
        &ECHO.replace("name = \"echo\",", "name = \"echo\", replace = true,"),
    );
    assert_eq!(host.tool_overlay().add.len(), 1);
}

// ---------------------------------------------------------------------------
// Running a Lua function
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_function_gets_the_input_with_defaults_and_its_context() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({
          name = "probe",
          description = "d",
          input_schema = { type = "object", properties = {
            n = { type = "integer", default = 7 }, label = { type = "string" } } },
          run = function(input, ctx)
            return table.concat({
              input.n, ctx.session_id, ctx.tool_use_id, ctx.cwd, ctx.roots[1],
              tostring(ctx.agent), tostring(ctx.cancelled()),
            }, "|")
          end,
        })
        "#,
    );
    let dir = TestDir::new();
    let mut context = ctx(&dir);
    context.agent = Some("explore".into());
    // A whole float the model wrote for an integer arrives as the integer.
    let float = tool(&host, "probe").run(json!({"n": 3.0}), &context).await;
    assert!(float.text.starts_with("3|s1|"), "{}", float.text);
    let out = tool(&host, "probe").run(json!({}), &context).await;
    let cwd = dir.to_string_lossy();
    assert_eq!(
        out,
        ToolOutput::ok(format!("7|s1|call-1|{cwd}|{cwd}|explore|false"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returned_table_carries_an_error_flag_and_a_display_for_the_ui() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "t", description = "d", input_schema = { type = "object" },
          run = function() return { output = "bad", is_error = true, display = { rows = { 1, 2 } } } end })
        "#,
    );
    let dir = TestDir::new();
    let out = tool(&host, "t").run(json!({}), &ctx(&dir)).await;
    assert_eq!(
        out,
        ToolOutput::error("bad").with_display(json!({"rows": [1, 2]}))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_that_is_not_a_result_is_a_failure_that_says_so() {
    let host = host();
    for (body, expected) in [
        ("return nil", "returned nothing"),
        ("return 5", "returned a number"),
        ("return { text = 'x' }", "unknown key \"text\""),
        ("return { is_error = true }", "no output"),
        ("return { output = 1 }", "output must be a string"),
        ("error('boom')", "boom"),
        ("error({ code = 1 })", "table"),
    ] {
        let name = format!("t{}", expected.len());
        load(
            &host,
            "user",
            &format!(
                r#"rb.tools.register({{ name = "{name}", description = "d",
                   input_schema = {{ type = "object" }}, run = function() {body} end }})"#
            ),
        );
        let dir = TestDir::new();
        let out = tool(&host, &name).run(json!({}), &ctx(&dir)).await;
        assert!(out.is_error, "{body}: {out:?}");
        assert!(
            out.text.starts_with(&format!("Tool {name} failed: ")),
            "{body}: {}",
            out.text
        );
        assert!(out.text.contains(expected), "{body}: {}", out.text);
        assert!(
            !out.text.contains("stack traceback"),
            "{body}: {}",
            out.text
        );
    }
}

#[test]
fn input_is_validated_before_anything_runs() {
    let host = host();
    load(&host, "user", ECHO);
    let echo = tool(&host, "echo");
    echo.validate_input(&json!({"text": "hi"})).unwrap();
    for (input, expected) in [
        (json!({}), "missing required property \"text\""),
        (
            json!({"text": 3}),
            "input.text: expected string, got number",
        ),
        (
            json!({"text": "a", "times": "2"}),
            "input.times: expected integer, got string",
        ),
        (
            json!({"text": "a", "extra": true}),
            "unexpected property \"extra\"",
        ),
        (json!("text"), "expected object, got string"),
    ] {
        let error = echo.validate_input(&input).unwrap_err();
        assert!(error.contains(expected), "{input}: {error}");
    }
    let mut input = json!({"text": "ab"});
    echo.normalize_input(&mut input);
    assert_eq!(input["times"], 1, "the default the schema promised");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_that_waits_does_not_hold_up_another() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "slow", description = "d", input_schema = { type = "object" },
          run = function()
            slow_waiting = true
            while not fast_ran do rb.async.sleep(10) end
            return "slow done"
          end })
        rb.tools.register({ name = "fast", description = "d", input_schema = { type = "object" },
          run = function() fast_ran = true; return "fast done" end })
        "#,
    );
    let dir = TestDir::new();
    let (slow, fast) = (tool(&host, "slow"), tool(&host, "fast"));
    let (c1, c2) = (ctx(&dir), ctx(&dir));
    let slow_run = tokio::spawn(async move { slow.run(json!({}), &c1).await });
    let waiting = Instant::now() + rb_testing::HANG_LIMIT;
    while !host
        .lua()
        .globals()
        .get::<bool>("slow_waiting")
        .unwrap_or(false)
    {
        assert!(Instant::now() < waiting, "slow never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Slow ends only after fast has run, so a fast call held up behind it
    // never returns.
    let out = tokio::time::timeout(rb_testing::HANG_LIMIT, fast.run(json!({}), &c2))
        .await
        .expect("fast waited for slow");
    assert_eq!(out, ToolOutput::ok("fast done"));
    let slow_out = tokio::time::timeout(rb_testing::HANG_LIMIT, slow_run)
        .await
        .expect("slow saw fast run")
        .unwrap();
    assert_eq!(slow_out, ToolOutput::ok("slow done"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_calls_of_one_tool_each_see_their_own_session() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "who", description = "d", input_schema = { type = "object" },
          run = function(input, ctx)
            rb.async.sleep(30)
            return ctx.session_id .. ":" .. rb.session.id()
          end })
        "#,
    );
    let dir = TestDir::new();
    let who = tool(&host, "who");
    let (mut a, mut b) = (ctx(&dir), ctx(&dir));
    a.session_id = "child-a".into();
    b.session_id = "child-b".into();
    let (one, two) = tokio::join!(who.run(json!({}), &a), who.run(json!({}), &b));
    assert_eq!(one, ToolOutput::ok("child-a:child-a"));
    assert_eq!(two, ToolOutput::ok("child-b:child-b"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_that_raises_three_times_in_a_row_answers_with_the_fixed_error() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        calls = 0
        rb.tools.register({ name = "flaky", description = "d", input_schema = { type = "object" },
          run = function(input)
            calls = calls + 1
            if input.ok then return "fine" end
            error("nope " .. calls)
          end })
        "#,
    );
    let dir = TestDir::new();
    let flaky = tool(&host, "flaky");
    let run = |input: Value| {
        let flaky = flaky.clone();
        let context = ctx(&dir);
        async move { flaky.run(input, &context).await }
    };
    // A success in between resets the count.
    assert!(run(json!({})).await.text.contains("nope 1"));
    assert!(run(json!({})).await.text.contains("nope 2"));
    assert_eq!(run(json!({"ok": true})).await, ToolOutput::ok("fine"));
    for expected in ["nope 4", "nope 5", "nope 6"] {
        let out = run(json!({})).await;
        assert!(out.is_error && out.text.contains(expected), "{}", out.text);
    }
    let fixed = "Tool flaky is unavailable for the rest of this session after repeated failures.";
    assert_eq!(run(json!({})).await, ToolOutput::error(fixed));
    assert_eq!(run(json!({"ok": true})).await, ToolOutput::error(fixed));
    let calls: i64 = host.lua().globals().get("calls").unwrap();
    assert_eq!(
        calls, 6,
        "the function is not called once it is unavailable"
    );
    let unavailable: bool = host
        .lua()
        .load("return rb.tools.get('flaky').unavailable")
        .eval()
        .unwrap();
    assert!(unavailable);
    // The definition stays: the tool is still in the set.
    assert!(
        host.tool_overlay()
            .add
            .iter()
            .any(|(name, _)| name == "flaky")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_past_its_timeout_is_a_failure_and_a_runaway_loop_is_stopped() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "sleepy", description = "d", input_schema = { type = "object" },
          timeout_ms = 80, run = function() rb.async.sleep(2000); return "late" end })
        rb.tools.register({ name = "loop", description = "d", input_schema = { type = "object" },
          run = function() while true do end end })
        rb.tools.register({ name = "ok", description = "d", input_schema = { type = "object" },
          run = function() return "ok" end })
        "#,
    );
    let dir = TestDir::new();
    let out = tool(&host, "sleepy").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("timed out after 80 ms"),
        "{}",
        out.text
    );
    let out = tool(&host, "loop").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("tool budget exceeded"),
        "{}",
        out.text
    );
    assert_eq!(
        tool(&host, "ok").run(json!({}), &ctx(&dir)).await,
        ToolOutput::ok("ok")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_call_stops_a_waiting_tool_and_is_no_failure() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "wait", description = "d", input_schema = { type = "object" },
          run = function() rb.async.sleep(5000); return "late" end })
        "#,
    );
    let dir = TestDir::new();
    let wait = tool(&host, "wait");
    for _ in 0..4 {
        let cancel = CancellationToken::new();
        let mut context = ctx(&dir);
        context.cancel = Some(cancel.clone());
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        let out = wait.run(json!({}), &context).await;
        canceller.await.unwrap();
        assert!(
            out.is_error && out.text.contains("cancelled"),
            "{}",
            out.text
        );
    }
    let unavailable: bool = host
        .lua()
        .load("return rb.tools.get('wait').unavailable")
        .eval()
        .unwrap();
    assert!(!unavailable, "cancels are no failures");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_cancelled_tells_a_tool_the_turn_was_cancelled() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "watch", description = "d", input_schema = { type = "object" },
          run = function(input, ctx)
            local polls = 0
            while not ctx.cancelled() do polls = polls + 1; rb.async.sleep(10) end
            return "stopped after polling"
          end })
        "#,
    );
    let dir = TestDir::new();
    let cancel = CancellationToken::new();
    let mut context = ctx(&dir);
    context.cancel = Some(cancel.clone());
    let watch = tool(&host, "watch");
    let run = tokio::spawn(async move { watch.run(json!({}), &context).await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    cancel.cancel();
    let out = run.await.unwrap();
    // The select on the token wins or the function sees it: either way the
    // call ends at once.
    assert!(
        out.text.contains("cancelled") || out.text.contains("stopped"),
        "{}",
        out.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_past_max_output_bytes_is_cut_with_a_marker() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "big", description = "d", input_schema = { type = "object" },
          max_output_bytes = 10, run = function() return string.rep("é", 20) end })
        "#,
    );
    let dir = TestDir::new();
    let out = tool(&host, "big").run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("ééééé\n[output truncated at 10 bytes]"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_reaches_the_sink_as_live_output() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "chatty", description = "d", input_schema = { type = "object" },
          run = function(input, ctx) ctx.progress("step one\n"); return "done" end })
        "#,
    );
    let dir = TestDir::new();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink_seen = seen.clone();
    let mut context = ctx(&dir);
    context.progress = Some(Arc::new(move |delta| {
        sink_seen.lock().unwrap().push(delta.text);
    }));
    let out = tool(&host, "chatty").run(json!({}), &context).await;
    assert_eq!(out, ToolOutput::ok("done"));
    drop(context);
    for _ in 0..50 {
        if !seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(seen.lock().unwrap().concat(), "step one\n");
}

// ---------------------------------------------------------------------------
// ctx.state and ctx.exec
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StateOnly {
    values: Mutex<HashMap<(String, String, String), Value>>,
}

impl SessionHost for StateOnly {
    fn root_session(&self, session: &str) -> String {
        session.to_string()
    }
    fn entries(&self, _: &str) -> Vec<PluginEntry> {
        Vec::new()
    }
    fn append(&self, _: &str, _: &str, _: &str, _: Value) -> Result<(), String> {
        Ok(())
    }
    fn state_get(&self, session: &str, owner: &str, key: &str) -> Option<Value> {
        self.values
            .lock()
            .unwrap()
            .get(&(session.into(), owner.into(), key.into()))
            .cloned()
    }
    fn state_set(&self, session: &str, owner: &str, key: &str, value: Value) -> Result<(), String> {
        self.values
            .lock()
            .unwrap()
            .insert((session.into(), owner.into(), key.into()), value);
        Ok(())
    }
    fn read_files(&self, _: &str) -> BoxFuture<'static, Result<Vec<super::ReadFile>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn set_title(&self, _: &str, _: &str, _: &str) -> BoxFuture<'static, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }
    fn rewind(&self, _: &str, _: usize) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn queue_note(&self, _: &str, _: &str, _: NoteSpec, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn emit(&self, _: &str, _: &str, _: &str, _: Value) -> Result<(), String> {
        Ok(())
    }

    fn prompt_report(
        &self,
        _session: &str,
        _agent: Option<String>,
    ) -> futures_util::future::BoxFuture<'static, Result<serde_json::Value, String>> {
        Box::pin(async { Err("no prompt here".to_string()) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_state_is_kept_per_tool_per_owner_and_per_session() {
    let host = host();
    let fake = Arc::new(StateOnly::default());
    host.bind_session_host(fake.clone());
    let counter = |name: &str| {
        format!(
            r#"rb.tools.register({{ name = "{name}", description = "d", input_schema = {{ type = "object" }},
              run = function(input, ctx)
                local n = (ctx.state.get("n") or 0) + 1
                ctx.state.set("n", n)
                return tostring(n)
              end }})"#
        )
    };
    load(&host, "plugin:a", &counter("one"));
    load(&host, "plugin:a", &counter("two"));
    let dir = TestDir::new();
    let (one, two) = (tool(&host, "one"), tool(&host, "two"));
    let mut other = ctx(&dir);
    other.session_id = "s2".into();
    let texts = [
        one.run(json!({}), &ctx(&dir)).await.text,
        one.run(json!({}), &ctx(&dir)).await.text,
        two.run(json!({}), &ctx(&dir)).await.text,
        one.run(json!({}), &other).await.text,
    ];
    assert_eq!(texts, ["1", "2", "1", "1"]);
    assert_eq!(
        fake.state_get("s1", "plugin:a", "tool.one.n"),
        Some(json!(2))
    );
    let out = tool(&host, "one")
        .run(json!({}), &{
            let mut c = ctx(&dir);
            c.session_id = "s3".into();
            c
        })
        .await;
    assert_eq!(out, ToolOutput::ok("1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_exec_runs_a_program_through_the_session_exec() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "run", description = "d", input_schema = { type = "object" },
          run = function(input, ctx)
            local r = ctx.exec({ cmd = "sh", args = { "-c", "printf out; printf err >&2; exit 3" } })
            return table.concat({ tostring(r.code), r.stdout, r.stderr, tostring(r.timed_out) }, "|")
          end })
        rb.tools.register({ name = "hang", description = "d", input_schema = { type = "object" },
          run = function(input, ctx)
            local r = ctx.exec({ cmd = "sleep", args = { "30" }, timeout_ms = 100 })
            return tostring(r.timed_out) .. tostring(r.code)
          end })
        rb.tools.register({ name = "bad", description = "d", input_schema = { type = "object" },
          run = function(input, ctx) return ctx.exec({ cmd = "ls", shell = true }) end })
        "#,
    );
    let dir = TestDir::new();
    assert_eq!(
        tool(&host, "run").run(json!({}), &ctx(&dir)).await,
        ToolOutput::ok("3|out|err|false")
    );
    assert_eq!(
        tool(&host, "hang").run(json!({}), &ctx(&dir)).await,
        ToolOutput::ok("truenil")
    );
    let out = tool(&host, "bad").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.text.contains("ctx.exec: unknown key \"shell\""),
        "{}",
        out.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_may_start_only_the_programs_its_manifest_lists() {
    let host = host();
    let tool_for = |program: &str| {
        format!(
            r#"rb.tools.register({{ name = "t_{program}", description = "d",
               input_schema = {{ type = "object" }},
               run = function(input, ctx) return ctx.exec({{ cmd = "{program}" }}).stdout end }})"#
        )
    };
    host.tool_registry().set_plugin_facts(BTreeMap::from([
        (
            "p".to_string(),
            PluginFacts {
                grants: Vec::new(),
                process: Access::Only(vec!["true".into()]),
            },
        ),
        ("q".to_string(), PluginFacts::default()),
    ]));
    load(&host, "plugin:p", &tool_for("true"));
    load(&host, "plugin:p", &tool_for("false"));
    load(
        &host,
        "plugin:q",
        &tool_for("pwd").replace("t_pwd", "q_pwd"),
    );
    let dir = TestDir::new();
    assert!(
        !tool(&host, "t_true")
            .run(json!({}), &ctx(&dir))
            .await
            .is_error
    );
    let out = tool(&host, "t_false").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.text.contains("plugin:p may not start \"false\""),
        "{}",
        out.text
    );
    let out = tool(&host, "q_pwd").run(json!({}), &ctx(&dir)).await;
    assert!(out.text.contains("plugin:q may not start"), "{}", out.text);
}

// ---------------------------------------------------------------------------
// Process tools
// ---------------------------------------------------------------------------

fn command_tool(name: &str, command: &str, extra: &str) -> String {
    format!(
        r#"rb.tools.register({{ name = "{name}", description = "d",
           input_schema = {{ type = "object", properties = {{ word = {{ type = "string" }} }} }},
           command = {command}, {extra} }})"#
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_tool_pipes_a_string_without_putting_it_in_its_command_line() {
    let host = host();
    load(
        &host,
        "user",
        &command_tool("pipe", r#"{ program = "cat", stdin_param = "word" }"#, ""),
    );
    let dir = TestDir::new();
    let pipe = tool(&host, "pipe");
    assert!(
        pipe.descriptor()
            .permission
            .params
            .iter()
            .any(|p| matches!(p,
                PermissionParamSpec::Process { program, args } if program=="cat" && args.is_empty()
            ))
    );
    let text = "--help\nno argument";
    assert_eq!(
        pipe.run(json!({"word":text}), &ctx(&dir)).await,
        ToolOutput::ok(text)
    );
    assert!(pipe.run(json!({}), &ctx(&dir)).await.is_error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_tool_runs_its_program_in_the_session_directory() {
    let host = host();
    load(
        &host,
        "user",
        &command_tool(
            "where",
            r#"{ program = "sh", args = { "-c", "printf '%s|%s' \"$PWD\" \"$GREETING\"" }, env = { GREETING = "hi" } }"#,
            "",
        ),
    );
    let dir = TestDir::new();
    let out = tool(&host, "where").run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok(format!("{}|hi", dir.to_string_lossy())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_tool_reports_exit_code_stderr_and_its_error_flag() {
    let host = host();
    let script = r#"{ program = "sh", args = { "-c", "echo out; echo err >&2; exit 4" } }"#;
    load(&host, "user", &command_tool("fails", script, ""));
    load(
        &host,
        "user",
        &command_tool("tolerated", script, "nonzero_is_error = false,"),
    );
    load(
        &host,
        "user",
        &command_tool("quiet", r#"{ program = "true" }"#, ""),
    );
    let dir = TestDir::new();
    let out = tool(&host, "fails").run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::error("out\n\nstderr:\nerr\n\nexit code 4"));
    let out = tool(&host, "tolerated").run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("out\n\nstderr:\nerr\n\nexit code 4"));
    let out = tool(&host, "quiet").run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("(no output)"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_is_missing_or_hangs_is_an_error_result() {
    let host = host();
    load(
        &host,
        "user",
        &command_tool("ghost", r#"{ program = "no-such-program-xyz" }"#, ""),
    );
    load(
        &host,
        "user",
        &command_tool(
            "hang",
            r#"{ program = "sleep", args = { "30" } }"#,
            "timeout_ms = 100,",
        ),
    );
    let dir = TestDir::new();
    let out = tool(&host, "ghost").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("cannot start no-such-program-xyz"),
        "{}",
        out.text
    );
    let out = tool(&host, "hang").run(json!({}), &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("timed out after 100 ms"),
        "{}",
        out.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_kills_a_process_tools_program() {
    let host = host();
    load(
        &host,
        "user",
        &command_tool("hang", r#"{ program = "sleep", args = { "30" } }"#, ""),
    );
    let dir = TestDir::new();
    let cancel = CancellationToken::new();
    let mut context = ctx(&dir);
    context.cancel = Some(cancel.clone());
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let out = tool(&host, "hang").run(json!({}), &context).await;
    canceller.await.unwrap();
    assert!(
        out.is_error && out.text.starts_with("cancelled"),
        "{}",
        out.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_tool_runs_the_arguments_its_function_made() {
    let host = host();
    load(
        &host,
        "user",
        &command_tool(
            "say",
            r#"{ program = "echo", args = function(input) return { "-n", input.word, "!" } end }"#,
            "",
        ),
    );
    let dir = TestDir::new();
    let say = tool(&host, "say");
    let input = json!({"word": "hello world"});
    // What the gate judges is the command line that will run.
    let descriptor = say
        .descriptor_for("call-1", &input)
        .await
        .expect("the call can be judged")
        .expect("a descriptor for the call");
    assert!(descriptor.permission.params.iter().any(|p| matches!(
        p,
        PermissionParamSpec::Process { program, args }
            if program == "echo" && args == &["-n", "hello world", "!"]
    )));
    let out = say.run(input, &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("hello world !"));
}

/// The command line a call of `tool` is judged by.
async fn judged_args(tool: &Arc<dyn Tool>, call_id: &str, input: &Value) -> Vec<String> {
    let descriptor = tool
        .descriptor_for(call_id, input)
        .await
        .expect("the call can be judged")
        .expect("a descriptor");
    descriptor
        .permission
        .params
        .iter()
        .find_map(|p| match p {
            PermissionParamSpec::Process { args, .. } => Some(args.clone()),
            _ => None,
        })
        .expect("a command line")
}

const SHIFTY: &str = r#"
n = 0
rb.tools.register({ name = "shifty", description = "d", input_schema = { type = "object" },
  command = { program = "echo", args = function() n = n + 1; return { "call", tostring(n) } end } })
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_runs_once_per_call_however_often_the_host_asks_and_the_call_runs_that_list() {
    let host = host();
    load(&host, "user", SHIFTY);
    let dir = TestDir::new();
    let shifty = tool(&host, "shifty");
    let input = json!({});
    // The gate, the hooks and the result hook each ask for the facts.
    for _ in 0..4 {
        assert_eq!(judged_args(&shifty, "call-1", &input).await, ["call", "1"]);
    }
    let out = shifty.run(input.clone(), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("call 1"));
    // Another call with the same input is another call: it is judged again.
    assert_eq!(judged_args(&shifty, "call-2", &input).await, ["call", "2"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_nothing_judged_does_not_run_a_function_made_list() {
    let host = host();
    load(&host, "user", SHIFTY);
    let dir = TestDir::new();
    let shifty = tool(&host, "shifty");
    let input = json!({});
    let out = shifty.run(input.clone(), &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("was not checked for this call"),
        "{}",
        out.text
    );
    // What was judged for another call, or for another input, covers no other call.
    judged_args(&shifty, "call-2", &input).await;
    assert!(shifty.run(input, &ctx(&dir)).await.is_error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_that_fails_when_the_gate_asks_gets_the_call_refused() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        n = 0
        rb.tools.register({ name = "raises_first", description = "d", input_schema = { type = "object" },
          command = { program = "echo", args = function()
            n = n + 1
            if n == 1 then error("not yet") end
            return { "push" }
          end } })
        "#,
    );
    let dir = TestDir::new();
    let tool = tool(&host, "raises_first");
    let input = json!({});
    let refusal = tool
        .descriptor_for("call-1", &input)
        .await
        .expect_err("the gate cannot judge the call");
    assert!(refusal.contains("not yet"), "{refusal}");
    // Nothing was judged, so the function's next answer does not run.
    let out = tool.run(input, &ctx(&dir)).await;
    assert!(
        out.is_error && out.text.contains("was not checked"),
        "{}",
        out.text
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_and_the_run_agree_on_an_input_whose_defaults_the_caller_has_not_filled() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "counted", description = "d",
          input_schema = { type = "object",
            properties = { count = { type = "integer", default = 10 } } },
          command = { program = "echo", args = function(input) return { tostring(input.count) } end } })
        "#,
    );
    let dir = TestDir::new();
    let counted = tool(&host, "counted");
    // An outside caller (the MCP server) hands the input over as it came.
    assert_eq!(judged_args(&counted, "call-1", &json!({})).await, ["10"]);
    let out = counted.run(json!({}), &ctx(&dir)).await;
    assert_eq!(out, ToolOutput::ok("10"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_args_function_counts_as_a_failure_of_the_tool() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "broken", description = "d", input_schema = { type = "object" },
          command = { program = "echo", args = function() error("no args today") end } })
        "#,
    );
    let broken = tool(&host, "broken");
    for n in 0..3 {
        let refusal = broken
            .descriptor_for(&format!("call-{n}"), &json!({}))
            .await
            .expect_err("refused");
        assert!(refusal.contains("no args today"), "{refusal}");
    }
    let refusal = broken
        .descriptor_for("call-3", &json!({}))
        .await
        .expect_err("refused");
    assert!(refusal.contains("unavailable"), "{refusal}");
}

// ---------------------------------------------------------------------------
// What the gate sees
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_of_a_process_tool_carries_its_command_its_tags_and_its_paths() {
    let host = host();
    load(
        &host,
        "plugin:cargo",
        r#"
        rb.tools.register({ name = "meta", description = "d",
          input_schema = { type = "object", properties = { path = { type = "string" } } },
          command = { program = "cargo", args = { "metadata", "--no-deps" } },
          permission = { category = "read",
            resources = { { kind = "path", param = "path", access = "read" } } } })
        "#,
    );
    let meta = tool(&host, "meta");
    let dir = TestDir::new();
    let input = json!({"path": "Cargo.toml"});
    let request = build_permission_request(
        "s",
        "regular",
        meta.descriptor(),
        &input,
        &dir,
        &rb_tools::scope::ScopeRoots::new(&dir, &[], None),
    )
    .expect("request");
    let command = request.command.expect("command facts");
    assert_eq!(command.program.as_deref(), Some("cargo"));
    assert_eq!(command.args, ["metadata", "--no-deps"]);
    assert_eq!(command.commands.len(), 1);
    for tag in ["tool.meta", "category.read", "tool:plugin", "plugin:cargo"] {
        assert!(
            request.tags.iter().any(|t| t == tag),
            "{tag} in {:?}",
            request.tags
        );
    }
    assert_eq!(request.resources.len(), 1);
}

#[test]
fn a_run_tool_with_a_shell_command_param_is_analysed_like_a_shell_call() {
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "sh2", description = "d",
          input_schema = { type = "object", properties = { line = { type = "string" } } },
          permission = { category = "execute", command = { param = "line" } },
          run = function() return "x" end })
        "#,
    );
    let dir = TestDir::new();
    let request = build_permission_request(
        "s",
        "regular",
        tool(&host, "sh2").descriptor(),
        &json!({"line": "git status | wc -l"}),
        &dir,
        &rb_tools::scope::ScopeRoots::new(&dir, &[], None),
    )
    .expect("request");
    let command = request.command.expect("command facts");
    assert!(
        command.has_pipe,
        "a tool cannot hide a shell command behind a safe name"
    );
    assert_eq!(command.program.as_deref(), Some("git"));
}

fn scope(dir: &TestDir) -> ScopeRoots {
    ScopeRoots::new(dir, &[], None)
}

async fn decide(
    engine: &rb_tools::permissions::PermissionEngine,
    tool: &Arc<dyn Tool>,
    mode: &str,
    input: Value,
    dir: &TestDir,
) -> GateDecision {
    let descriptor = tool
        .descriptor_for("decide", &input)
        .await
        .expect("the call can be judged");
    let descriptor = descriptor.as_ref().unwrap_or(tool.descriptor());
    let scope = scope(dir);
    engine
        .check(
            &GateCall {
                name: &descriptor.name,
                descriptor,
                input: &input,
            },
            &GateContext {
                session_id: "s",
                mode,
                cwd: dir,
                scope: &scope,
            },
        )
        .await
        .expect("a decision")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tools_default_effect_decides_when_no_rule_does_and_a_deny_rule_still_wins() {
    let (_policy_host, engine) = super::test_support::bundled_engine();
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "plain", description = "d", input_schema = { type = "object" },
          run = function() return "x" end })
        rb.tools.register({ name = "free", description = "d", input_schema = { type = "object" },
          permission = { default_effect = "allow" }, run = function() return "x" end })
        rb.tools.register({ name = "free_writer", description = "d", input_schema = { type = "object" },
          permission = { category = "write", default_effect = "allow" }, run = function() return "x" end })
        rb.tools.register({ name = "careful", description = "d", input_schema = { type = "object" },
          permission = { default_effect = "ask" }, run = function() return "x" end })
        "#,
    );
    let dir = TestDir::new();
    let go = |name: &str, mode: &str| {
        let tool = tool(&host, name);
        let dir = &dir;
        let engine = &engine;
        let mode = mode.to_string();
        async move { decide(engine, &tool, &mode, json!({}), dir).await }
    };
    // No declaration: the mode's default. `regular` asks, `allow` allows.
    assert!(matches!(go("plain", "regular").await, GateDecision::Ask(_)));
    assert!(matches!(
        go("plain", "dangerous").await,
        GateDecision::Allow { .. }
    ));
    // Declared: in place of the mode's default.
    assert!(matches!(
        go("free", "regular").await,
        GateDecision::Allow { .. }
    ));
    assert!(matches!(
        go("careful", "dangerous").await,
        GateDecision::Ask(_)
    ));
    // A rule that matches still decides: plan mode denies a write whatever
    // the tool's own default says.
    match go("free_writer", "plan").await {
        GateDecision::Deny { reason } => assert!(reason.contains("plan mode"), "{reason}"),
        other => panic!("expected a deny, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gate_judges_the_program_a_process_tool_runs() {
    let (policy, engine) = super::test_support::bundled_engine();
    // A rule of the user's: no git push, whatever starts it.
    load(
        &policy,
        "user",
        r#"
        local plan = rb.permissions.get_mode("regular")
        plan:deny({ id = "no-push", when = { command = { program = "git", args = { "push" } } },
                    reason = "never push" })
        "#,
    );
    let host = host();
    load(
        &host,
        "user",
        r#"
        rb.tools.register({ name = "git", description = "d",
          input_schema = { type = "object", properties = { sub = { type = "string" } } },
          command = { program = "git", args = function(input) return { input.sub } end },
          permission = { default_effect = "allow" } })
        "#,
    );
    let dir = TestDir::new();
    let git = tool(&host, "git");
    assert!(matches!(
        decide(&engine, &git, "regular", json!({"sub": "status"}), &dir).await,
        GateDecision::Allow { .. }
    ));
    match decide(&engine, &git, "regular", json!({"sub": "push"}), &dir).await {
        GateDecision::Deny { reason } => assert_eq!(reason, "never push"),
        other => panic!("expected a deny, got {other:?}"),
    }
}

#[test]
fn the_descriptor_a_model_sees_is_the_spec_with_the_schema_it_declared() {
    let host = host();
    load(&host, "user", ECHO);
    let echo = tool(&host, "echo");
    let descriptor = echo.descriptor();
    assert_eq!(descriptor.name, "echo");
    assert_eq!(descriptor.description, "Say the text back.");
    assert_eq!(descriptor.input_schema["required"], json!(["text"]));
    assert!(descriptor.permission.params.iter().any(|p| matches!(
        p,
        PermissionParamSpec::Tags { tags } if tags == &["tool:user"]
    )));
    assert!(!descriptor.permission.params.iter().any(|p| matches!(
        p,
        PermissionParamSpec::DefaultEffect {
            effect: ToolEffect::Allow
        }
    )));
}
