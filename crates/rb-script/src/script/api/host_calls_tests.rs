//! `rb.notify`, `rb.model.complete` and `rb.spawn` from Lua, against a
//! session host that records what the bindings ask of the engine.

use super::host::{Completed, ModelChoice, SpawnDone};
use super::spawn::Chosen;
use super::test_support::*;
use rb_schema::ipc::NoticeLevel;
use rb_schema::model::ReasoningEffort;
use rb_schema::transcript::Role;
use rb_schema::usage::Usage;
use rb_testing::TestDir;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn host() -> (TestDir, Arc<crate::script::LuaHost>, Arc<Recording>) {
    let dir = TestDir::new();
    let host = host_in(dir.path(), dir.path());
    let recording = Recording::bind(&host);
    (dir, host, recording)
}

// ---------------------------------------------------------------------------
// rb.notify
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_sends_a_notice_to_the_callbacks_session_from_its_owner() {
    let (_dir, host, recording) = host();
    plugins(&host, &[("builder", json!({}), json!([]))]);
    run_as(
        &host,
        "plugin:builder",
        "child-3",
        r#"rb.notify({ text = "build done", title = "build", level = "warn", desktop = true })"#,
    )
    .await
    .unwrap();
    ok(&host, "user", r#"rb.notify({ text = "plain" })"#).await;
    let notices = recording.notices.lock().unwrap().clone();
    assert_eq!(notices.len(), 2);
    let (session, source, notice) = &notices[0];
    assert_eq!(
        (session.as_str(), source.as_str()),
        ("child-3", "plugin:builder")
    );
    assert_eq!(notice.text, "build done");
    assert_eq!(notice.title.as_deref(), Some("build"));
    assert_eq!(notice.level, NoticeLevel::Warn);
    assert!(notice.desktop);
    let (session, source, notice) = &notices[1];
    assert_eq!((session.as_str(), source.as_str()), ("s1", "user"));
    assert_eq!(notice.level, NoticeLevel::Info);
    assert!(!notice.desktop && notice.title.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_refuses_a_bad_notice() {
    let (_dir, host, recording) = host();
    for (code, needle) in [
        (r#"rb.notify({})"#, "text is required"),
        (r#"rb.notify({ text = "  " })"#, "text is empty"),
        (
            r#"rb.notify({ text = "x", level = "loud" })"#,
            "level is \"loud\", expected info, warn or error",
        ),
        (
            r#"rb.notify({ text = "x", desktop = "yes" })"#,
            "desktop must be a boolean",
        ),
        (
            r#"rb.notify({ text = "x", sound = true })"#,
            "unknown option",
        ),
        (
            r#"rb.notify({ text = string.rep("x", 5000) })"#,
            "at most 4096 bytes",
        ),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
    assert!(recording.notices.lock().unwrap().is_empty());
}

#[test]
fn notify_is_not_available_while_loading() {
    let (_dir, host, _recording) = host();
    host.set_hook_owner("user");
    let error = host
        .run_user_init(
            std::path::Path::new("init.lua"),
            r#"rb.notify({ text = "x" })"#,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("rb.notify: runs in a callback, not while the files load"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// rb.model.complete
// ---------------------------------------------------------------------------

fn answer(recording: &Recording) {
    *recording.answer.lock().unwrap() = Some(Ok(Completed {
        text: "the reply".to_string(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: Some(40),
            ..Usage::default()
        },
        provider: "zai".to_string(),
        model: "glm".to_string(),
        cost_usd: Some(0.5),
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_sends_one_request_and_returns_text_usage_provider_and_model() {
    let (_dir, host, recording) = host();
    answer(&recording);
    let got = ok(
        &host,
        "user",
        r#"
        local r = rb.model.complete({ prompt = "summarize", system = "be brief" })
        return { r.text, r.provider, r.model, r.usage.input_tokens, r.usage.output_tokens,
                 r.usage.cache_read_tokens, r.usage.total_tokens, r.usage.cost_usd,
                 r.usage.cache_write_tokens == nil }
        "#,
    )
    .await;
    assert_eq!(
        got,
        json!(["the reply", "zai", "glm", 100, 20, 40, 120, 0.5, true])
    );
    let (session, owner, request) = recording.completions.lock().unwrap()[0].clone();
    assert_eq!((session.as_str(), owner.as_str()), ("s1", "user"));
    assert_eq!(
        request.messages,
        vec![(Role::User, "summarize".to_string())]
    );
    assert_eq!(request.system.as_deref(), Some("be brief"));
    assert_eq!(request.model, ModelChoice::Small);
    assert_eq!(request.max_tokens, 1024);
    assert_eq!(request.reasoning, ReasoningEffort::Off);
    assert_eq!(request.timeout, Duration::from_secs(60));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_takes_messages_a_model_choice_and_limits() {
    let (_dir, host, recording) = host();
    answer(&recording);
    for model in ["session", "small", "anthropic/claude-haiku"] {
        ok(
            &host,
            "user",
            &format!(
                r#"rb.model.complete({{
                  messages = {{ {{ role = "user", text = "a" }}, {{ role = "assistant", text = "b" }}, {{ role = "user", text = "c" }} }},
                  model = "{model}", max_tokens = 50, reasoning = "high", timeout_ms = 5000,
                }})"#
            ),
        )
        .await;
    }
    let seen = recording.completions.lock().unwrap().clone();
    let models: Vec<ModelChoice> = seen.iter().map(|(_, _, r)| r.model.clone()).collect();
    assert_eq!(
        models,
        [
            ModelChoice::Session,
            ModelChoice::Small,
            ModelChoice::Named("anthropic/claude-haiku".to_string())
        ]
    );
    let request = &seen[0].2;
    assert_eq!(
        request.messages,
        vec![
            (Role::User, "a".to_string()),
            (Role::Assistant, "b".to_string()),
            (Role::User, "c".to_string())
        ]
    );
    assert_eq!(
        (request.max_tokens, request.reasoning),
        (50, ReasoningEffort::High)
    );
    assert_eq!(request.timeout, Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_refuses_a_bad_spec_and_raises_the_hosts_error() {
    let (_dir, host, recording) = host();
    for (code, needle) in [
        (r#"rb.model.complete({})"#, "give prompt or messages"),
        (
            r#"rb.model.complete({ prompt = "a", messages = {} })"#,
            "give prompt or messages, not both",
        ),
        (
            r#"rb.model.complete({ messages = { { role = "assistant", text = "a" } } })"#,
            "the last message must be the user's",
        ),
        (
            r#"rb.model.complete({ prompt = "a", model = "huge" })"#,
            "expected small, session or <provider>/<model>",
        ),
        (
            r#"rb.model.complete({ prompt = "a", reasoning = "max" })"#,
            "expected off, low, medium or high",
        ),
        (
            r#"rb.model.complete({ prompt = "a", max_tokens = 0 })"#,
            "max_tokens must be an integer",
        ),
        (
            r#"rb.model.complete({ prompt = "a", tools = {} })"#,
            "unknown option",
        ),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
    assert!(recording.completions.lock().unwrap().is_empty());
    *recording.answer.lock().unwrap() = Some(Err("the provider is down".to_string()));
    let error = refused(&host, "user", r#"rb.model.complete({ prompt = "a" })"#).await;
    assert!(error.contains("the provider is down"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_needs_the_model_capability_and_its_usage_carries_its_name() {
    let (_dir, host, recording) = host();
    answer(&recording);
    plugins(
        &host,
        &[
            ("bare", json!({}), json!([])),
            ("thinker", json!({ "model": true }), json!([])),
        ],
    );
    let error = refused(
        &host,
        "plugin:bare",
        r#"return rb.model.complete({ prompt = "a" })"#,
    )
    .await;
    assert!(
        error.contains("rb.model.complete: plugin bare does not declare the model capability"),
        "{error}"
    );
    assert!(recording.completions.lock().unwrap().is_empty());
    run_as(
        &host,
        "plugin:thinker",
        "child-1",
        r#"return rb.model.complete({ prompt = "a" })"#,
    )
    .await
    .unwrap();
    let (session, owner, _) = recording.completions.lock().unwrap()[0].clone();
    assert_eq!(
        (session.as_str(), owner.as_str()),
        ("child-1", "plugin:thinker")
    );
}

// ---------------------------------------------------------------------------
// rb.spawn
// ---------------------------------------------------------------------------

const BACKEND: &str = r#"
rb.spawn.register_backend("remote", {
  description = "runs children elsewhere",
  start = function(plan, ctx)
    return { wait = function() return { text = "done" } end }
  end,
})
"#;

fn load(host: &crate::script::LuaHost, owner: &str, code: &str) -> Result<(), String> {
    host.set_hook_owner(owner);
    host.run_user_init(std::path::Path::new("init.lua"), code)
        .map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_backend_lists_it_and_set_default_marks_it() {
    let (_dir, host, _recording) = host();
    load(&host, "user", BACKEND).unwrap();
    let before = ok(&host, "user", r#"return rb.spawn.list_backends()"#).await;
    assert_eq!(
        before,
        json!([
            { "name": "in-process", "owner": "builtin", "default": true, "description": "a session of this daemon" },
            { "name": "remote", "owner": "user", "default": false, "description": "runs children elsewhere" },
        ])
    );
    load(&host, "user", r#"rb.spawn.set_default("remote")"#).unwrap();
    let after = ok(
        &host,
        "user",
        r#"return { rb.spawn.list_backends()[1].default, rb.spawn.list_backends()[2].default }"#,
    )
    .await;
    assert_eq!(after, json!([false, true]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_needs_the_spawn_backend_grant_to_register_or_set_the_default() {
    let (_dir, host, _recording) = host();
    plugins(
        &host,
        &[
            ("plain", json!({}), json!([])),
            ("fabric", json!({}), json!([grant("spawn_backend")])),
        ],
    );
    let error = load(&host, "plugin:plain", BACKEND).unwrap_err();
    assert!(
        error.contains("plugin plain needs the spawn_backend grant"),
        "{error}"
    );
    load(&host, "plugin:fabric", BACKEND).unwrap();
    let error = load(&host, "plugin:plain", r#"rb.spawn.set_default("remote")"#).unwrap_err();
    assert!(
        error.contains("plugin plain needs the spawn_backend grant"),
        "{error}"
    );
    load(&host, "plugin:fabric", r#"rb.spawn.set_default("remote")"#).unwrap();
    let owner = ok(&host, "user", r#"return rb.spawn.list_backends()[2].owner"#).await;
    assert_eq!(owner, json!("plugin:fabric"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_default_beats_a_plugins_and_the_agent_and_the_call_beat_the_default() {
    let (_dir, host, _recording) = host();
    plugins(
        &host,
        &[("fabric", json!({}), json!([grant("spawn_backend")]))],
    );
    load(&host, "plugin:fabric", BACKEND).unwrap();
    load(
        &host,
        "plugin:fabric",
        r#"rb.spawn.register_backend("other", { start = function() end }) rb.spawn.set_default("remote")"#,
    )
    .unwrap();
    let api = host.spawn_backends();
    let name = |chosen: Result<Chosen, String>| match chosen.unwrap() {
        Chosen::InProcess => "in-process".to_string(),
        Chosen::Lua(backend) => rb_tools_name(&backend),
    };
    assert_eq!(
        name(api.choose(None, None)),
        "remote",
        "the plugin's default"
    );
    load(&host, "user", r#"rb.spawn.set_default("other")"#).unwrap();
    assert_eq!(
        name(api.choose(None, None)),
        "other",
        "the user's claim wins"
    );
    assert_eq!(
        name(api.choose(None, Some("remote"))),
        "remote",
        "the agent's backend"
    );
    assert_eq!(
        name(api.choose(Some("in-process"), Some("remote"))),
        "in-process",
        "the call's"
    );
    let error = api.choose(Some("nowhere"), None).err().unwrap();
    assert!(
        error.contains("no spawn backend named \"nowhere\" (known: in-process, other, remote)"),
        "{error}"
    );
}

fn rb_tools_name(backend: &Arc<super::spawn::LuaBackend>) -> String {
    use crate::spawn::SpawnBackend;
    backend.name().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_registration_refuses_bad_input_and_a_frozen_registry() {
    let (_dir, host, _recording) = host();
    load(&host, "user", BACKEND).unwrap();
    for (code, needle) in [
        (BACKEND, "already registered by user"),
        (
            r#"rb.spawn.register_backend("in-process", { start = function() end })"#,
            "is the built-in backend",
        ),
        (
            r#"rb.spawn.register_backend("Bad Name", { start = function() end })"#,
            "a name is 1 to 64",
        ),
        (r#"rb.spawn.register_backend("x", {})"#, "start is required"),
        (
            r#"rb.spawn.register_backend("x", { start = 1 })"#,
            "start must be a function",
        ),
        (
            r#"rb.spawn.register_backend("x", { start = function() end, wait = 1 })"#,
            "unknown key \"wait\"",
        ),
        (
            r#"rb.spawn.set_default("ghost")"#,
            "no spawn backend named \"ghost\"",
        ),
    ] {
        let error = load(&host, "user", code).unwrap_err();
        assert!(error.contains(needle), "{code}: {error}");
    }
    host.spawn_backends().freeze();
    let error = load(
        &host,
        "user",
        r#"rb.spawn.register_backend("late", { start = function() end })"#,
    )
    .unwrap_err();
    assert!(error.contains("registry frozen: use /reload"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_asks_the_engine_for_a_child_of_the_callbacks_session() {
    let (_dir, host, recording) = host();
    *recording.spawn_answer.lock().unwrap() = Some(Ok(SpawnDone {
        text: "found it".to_string(),
        is_error: false,
        child_session_id: "child-9".to_string(),
        agent: "explore".to_string(),
        result: None,
        changes: None,
    }));
    plugins(&host, &[("p", json!({}), json!([]))]);
    let got = run_as(
        &host,
        "plugin:p",
        "s-parent",
        r#"
        local r = rb.spawn.run("explore", "find the bug", { cwd = "sub", model = "fast", effort = "off", backend = "remote", mode = "plan" })
        return { r.text, r.is_error, r.child_session_id, r.agent }
        "#,
    )
    .await
    .unwrap();
    assert_eq!(got, json!(["found it", false, "child-9", "explore"]));
    let (session, run) = recording.spawns.lock().unwrap()[0].clone();
    assert_eq!(session, "s-parent");
    assert_eq!(
        (run.agent.as_str(), run.task.as_str()),
        ("explore", "find the bug")
    );
    assert_eq!(run.cwd.as_deref(), Some("sub"));
    assert_eq!(run.model.as_deref(), Some("fast"));
    assert_eq!(run.effort, Some(rb_schema::model::ReasoningEffort::Off));
    assert_eq!(run.backend.as_deref(), Some("remote"));
    assert_eq!(run.mode.as_deref(), Some("plan"));
    assert_eq!(run.owner, "plugin:p");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_raises_a_refusal_and_refuses_a_bad_option() {
    let (_dir, host, recording) = host();
    *recording.spawn_answer.lock().unwrap() = Some(Err(
        "the spawn of nobody was refused: no agent named nobody".to_string(),
    ));
    let error = refused(&host, "user", r#"return rb.spawn.run("nobody", "x")"#).await;
    assert!(error.contains("no agent named nobody"), "{error}");
    let error = refused(
        &host,
        "user",
        r#"return rb.spawn.run("a", "b", { depth = 3 })"#,
    )
    .await;
    assert!(error.contains("unknown option"), "{error}");
    let error = refused(
        &host,
        "user",
        r#"return rb.spawn.run("a", "b", { cwd = 3 })"#,
    )
    .await;
    assert!(error.contains("option cwd must be a string"), "{error}");
    let error = refused(
        &host,
        "user",
        r#"return rb.spawn.run("a", "b", { effort = "extreme" })"#,
    )
    .await;
    assert!(error.contains("option effort must be"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_with_its_callback_and_drops_the_request() {
    let (_dir, host, recording) = host();
    *recording.spawn_delay.lock().unwrap() = Some(Duration::from_secs(60));
    *recording.spawn_answer.lock().unwrap() = Some(Ok(SpawnDone {
        text: String::new(),
        is_error: false,
        child_session_id: "c".to_string(),
        agent: "a".to_string(),
        result: None,
        changes: None,
    }));
    ok(
        &host,
        "user",
        r#"
        local task = rb.async.run(function() rb.spawn.run("a", "b") end)
        rb.async.sleep(100)
        task:cancel()
        rb.async.sleep(100)
        "#,
    )
    .await;
    assert!(
        recording.spawn_dropped.load(Ordering::SeqCst),
        "the cancelled callback left its spawn running"
    );
}
