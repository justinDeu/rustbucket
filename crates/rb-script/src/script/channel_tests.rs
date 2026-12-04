//! `rb.emit` and `rb.rpc.register` seen from Lua, against a session host that
//! keeps what it is sent: who a payload is from, the session it is for, the
//! caps' refusals, and what a request's handler sees and may do
//! (`lua-api.md` 16).

use super::session_tests::{host, load, poke, say};
use super::{LuaHost, RpcRequest};
use serde_json::{Value, json};
use std::time::Duration;

fn request(session: &str, plugin: &str, method: &str, params: Value) -> RpcRequest {
    RpcRequest {
        session: session.to_string(),
        client: "tui".to_string(),
        plugin: plugin.to_string(),
        method: method.to_string(),
        params,
        timeout: Duration::from_secs(5),
    }
}

async fn ask(host: &LuaHost, plugin: &str, method: &str, params: Value) -> Result<Value, String> {
    host.rpc(request("s1", plugin, method, params)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_is_sent_for_the_callbacks_session_under_the_plugins_name() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.on("tool.call", function(ctx)
          rb.emit("items", { { text = "write tests", done = false } })
          rb.emit("count", 1)
        end)"#,
    );
    poke(&host, "s1", "x").await;
    poke(&host, "child", "x").await;
    let sent = fake.emitted();
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(
        sent[0],
        (
            "s1".to_string(),
            "todo".to_string(),
            "items".to_string(),
            json!([{ "text": "write tests", "done": false }])
        )
    );
    assert_eq!(sent[1].2, "count");
    assert_eq!(sent[2].0, "child", "a child's callback emits for the child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_and_the_projects_own_files_emit_under_their_own_names() {
    let (host, fake) = host();
    for owner in ["user", "project"] {
        load(
            &host,
            owner,
            &format!(r#"rb.on("tool.call", function(ctx) rb.emit("from", "{owner}") end)"#),
        );
    }
    poke(&host, "s", "x").await;
    let mut who: Vec<_> = fake.emitted().into_iter().map(|e| e.1).collect();
    who.sort();
    assert_eq!(who, ["project", "user"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nil_payload_is_a_null_that_clears_the_name() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.on("tool.call", function(ctx) rb.emit("items", nil) end)"#,
    );
    poke(&host, "s", "x").await;
    assert_eq!(fake.emitted()[0].3, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cap_the_host_enforces_reaches_the_plugin_as_an_error_naming_rb_emit() {
    let (host, fake) = host();
    fake.refuse_emits("the payload \"items\" is 70000 bytes, over the limit of 65536");
    load(
        &host,
        "plugin:todo",
        r#"rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.emit, "items", { 1 })
          return { deny = tostring(ok) .. ": " .. err }
        end)"#,
    );
    let said = say(&host, "s", "x").await;
    assert!(said.starts_with("false: "), "{said}");
    assert!(
        said.contains("rb.emit: the payload \"items\" is 70000 bytes"),
        "{said}"
    );
    assert!(fake.emitted().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_that_is_not_data_is_refused_before_it_is_sent() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.emit, "items", { f = function() end })
          return { deny = err }
        end)"#,
    );
    let said = say(&host, "s", "x").await;
    assert!(said.contains("rb.emit: payload"), "{said}");
    assert!(fake.emitted().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_is_for_callbacks_not_for_loading() {
    let (host, _fake) = host();
    host.set_hook_owner("plugin:todo");
    let error = host
        .run_user_init(std::path::Path::new("init.lua"), r#"rb.emit("items", 1)"#)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rb.emit: runs in a callback, not while the files load"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registered_handler_answers_with_its_params_and_context() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("toggle", function(params, ctx)
          return { next = params.index + 1, session = ctx.session_id, client = ctx.client,
                   in_session = rb.session.id() }
        end)"#,
    );
    let answer = ask(&host, "todo", "toggle", json!({ "index": 3 }))
        .await
        .unwrap();
    assert_eq!(
        answer,
        json!({ "next": 4, "session": "s1", "client": "tui", "in_session": "s1" })
    );
    assert_eq!(host.rpc_methods("todo"), ["toggle"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_may_wait_and_returns_nil_as_null() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("slow", function() rb.async.sleep(20) end)"#,
    );
    assert_eq!(
        ask(&host, "todo", "slow", Value::Null).await,
        Ok(Value::Null)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handlers_error_is_the_requests_error_with_the_plugin_and_method() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("boom", function() error("no such item") end)"#,
    );
    let error = ask(&host, "todo", "boom", Value::Null).await.unwrap_err();
    assert!(error.starts_with("[todo] rpc:boom: "), "{error}");
    assert!(error.contains("no such item"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_method_or_plugin_nobody_registered_says_so() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("toggle", function() return 1 end)"#,
    );
    let method = ask(&host, "todo", "nope", Value::Null).await.unwrap_err();
    assert_eq!(method, "todo has no rpc method \"nope\"");
    let plugin = ask(&host, "git", "toggle", Value::Null).await.unwrap_err();
    assert!(plugin.contains("no plugin named \"git\""), "{plugin}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_answers_only_for_itself() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:a",
        r#"rb.rpc.register("who", function() return "a" end)"#,
    );
    load(
        &host,
        "plugin:b",
        r#"rb.rpc.register("who", function() return "b" end)"#,
    );
    assert_eq!(ask(&host, "a", "who", Value::Null).await, Ok(json!("a")));
    assert_eq!(ask(&host, "b", "who", Value::Null).await, Ok(json!("b")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registering_a_method_again_replaces_the_handler() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("v", function() return 1 end)
           rb.rpc.register("v", function() return 2 end)"#,
    );
    assert_eq!(ask(&host, "todo", "v", Value::Null).await, Ok(json!(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_files_register_under_user() {
    let (host, _fake) = host();
    load(
        &host,
        "user",
        r#"rb.rpc.register("hello", function() return "hi" end)"#,
    );
    assert_eq!(
        ask(&host, "user", "hello", Value::Null).await,
        Ok(json!("hi"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_that_outlasts_the_timeout_is_cancelled() {
    let (host, _fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("hang", function() rb.async.sleep(5000) return 1 end)"#,
    );
    let mut slow = request("s1", "todo", "hang", Value::Null);
    slow.timeout = Duration::from_millis(60);
    let error = host.rpc(slow).await.unwrap_err();
    assert!(error.contains("timed out after 60 ms"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_is_a_user_started_callback_that_may_rewind() {
    let (host, fake) = host();
    fake.at("s1", 4);
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("back", function(params) rb.session.rewind(params.keep) return "done" end)"#,
    );
    assert_eq!(
        ask(&host, "todo", "back", json!({ "keep": 2 })).await,
        Ok(json!("done"))
    );
    assert_eq!(fake.rewinds_made(), [("s1".to_string(), 2)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handlers_emit_goes_to_the_requests_session() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:todo",
        r#"rb.rpc.register("push", function(params) rb.emit("items", params) return true end)"#,
    );
    let sent = host.rpc(request("s7", "todo", "push", json!([1, 2]))).await;
    assert_eq!(sent, Ok(json!(true)));
    let emitted = fake.emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].0, "s7");
    assert_eq!(emitted[0].3, json!([1, 2]));
}
