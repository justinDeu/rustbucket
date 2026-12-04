//! `rb.ui.request` and `rb.ui.plugin_state` on the UI's VM: what a call
//! queues, what a reply or a timeout does to its callback, and the refusals.

use super::*;
use serde_json::json;
use std::time::Duration;

fn host() -> UiLuaHost {
    UiLuaHost::new().expect("UiLuaHost::new ok")
}

fn eval(host: &UiLuaHost, source: &str) -> serde_json::Value {
    host.eval_json(source).unwrap_or_else(|e| panic!("{e:#}"))
}

fn eval_error(host: &UiLuaHost, source: &str) -> String {
    host.eval_json(source).unwrap_err().to_string()
}

fn put(host: &UiLuaHost, plugin: &str, name: &str, payload: serde_json::Value) {
    let mut payloads = BTreeMap::new();
    payloads.insert(
        plugin.to_string(),
        BTreeMap::from([(name.to_string(), payload)]),
    );
    host.registries
        .plugin_state
        .lock()
        .unwrap()
        .replace(payloads);
}

#[test]
fn plugin_state_reads_the_payload_the_runtime_kept_and_nil_for_the_rest() {
    let host = host();
    put(&host, "todo", "items", json!([{ "text": "a" }]));
    assert_eq!(
        eval(&host, "return rb.ui.plugin_state('todo', 'items')"),
        json!([{ "text": "a" }])
    );
    assert_eq!(
        eval(&host, "return rb.ui.plugin_state('todo', 'other')"),
        json!(null)
    );
    assert_eq!(
        eval(&host, "return rb.ui.plugin_state('git', 'items')"),
        json!(null)
    );
}

#[test]
fn a_request_is_queued_with_its_id_and_goes_out_once() {
    let host = host();
    let id = eval(
        &host,
        "return rb.ui.request('todo', 'toggle', { index = 3 })",
    );
    assert_eq!(id, json!(1));
    let second = eval(
        &host,
        "return rb.ui.request('git', 'status', nil, { session = false, timeout_ms = 500 })",
    );
    assert_eq!(second, json!(2));

    let out = host.take_plugin_requests();
    assert_eq!(out.len(), 2);
    assert_eq!(
        out[0],
        Outgoing {
            id: 1,
            session: true,
            plugin: "todo".into(),
            method: "toggle".into(),
            params: json!({ "index": 3 }),
            timeout_ms: 10_000,
        }
    );
    assert!(!out[1].session);
    assert_eq!(out[1].timeout_ms, 500);
    assert_eq!(out[1].params, json!(null));
    assert!(host.take_plugin_requests().is_empty());

    let mut out = out.into_iter();
    let wire = out.next().unwrap().into_request(Some("s-1"));
    assert!(matches!(
        wire,
        rb_ipc::ClientRequest::PluginRequest {
            session_id: Some(ref session),
            id: 1,
            timeout_ms: Some(10_000),
            ..
        } if session == "s-1"
    ));
    let wire = out.next().unwrap().into_request(Some("s-1"));
    assert!(matches!(
        wire,
        rb_ipc::ClientRequest::PluginRequest {
            session_id: None,
            ..
        }
    ));
}

#[test]
fn a_reply_reaches_on_reply_once() {
    let host = host();
    eval(
        &host,
        "seen = {}
         rb.ui.request('todo', 'toggle', { index = 1 }, {
           on_reply = function(reply, err) seen[#seen + 1] = { reply = reply, err = err } end })
         return nil",
    );
    host.take_plugin_requests();
    assert!(
        host.answer_plugin_request(1, Answer::Reply(json!({ "done": true })))
            .unwrap()
    );
    assert_eq!(
        eval(&host, "return seen"),
        json!([{ "reply": { "done": true } }])
    );
    assert!(
        !host
            .answer_plugin_request(1, Answer::Reply(json!(1)))
            .unwrap(),
        "a request is answered once"
    );
    assert_eq!(eval(&host, "return #seen"), json!(1));
    assert!(
        host.registries.callbacks.lock().unwrap().is_empty(),
        "the callback is let go"
    );
}

#[test]
fn an_error_answer_gives_on_reply_a_message_and_no_reply() {
    let host = host();
    eval(
        &host,
        "rb.ui.request('todo', 'toggle', {}, { on_reply = function(reply, err) seen = { reply = reply, err = err } end })
         return nil",
    );
    host.answer_plugin_request(1, Answer::Error("[todo] rpc:toggle: no such item".into()))
        .unwrap();
    assert_eq!(
        eval(&host, "return seen"),
        json!({ "err": "[todo] rpc:toggle: no such item" })
    );
}

#[test]
fn a_request_nobody_answers_times_out_with_a_message() {
    let host = host();
    eval(
        &host,
        "rb.ui.request('todo', 'slow', {}, { timeout_ms = 100, on_reply = function(reply, err) seen = err end })
         rb.ui.request('todo', 'later', {}, { timeout_ms = 60000 })
         return nil",
    );
    let deadline = host.plugin_request_deadline().expect("a request waits");
    let now = Instant::now();
    assert!(deadline > now + Duration::from_millis(100));
    assert!(
        deadline < now + Duration::from_secs(10),
        "the earliest counts"
    );

    assert!(host.expire_plugin_requests(now).is_empty());
    assert_eq!(eval(&host, "return seen"), json!(null));

    let errors = host.expire_plugin_requests(now + Duration::from_secs(10));
    assert!(errors.is_empty());
    let seen = eval(&host, "return seen");
    let message = seen.as_str().expect("an error message");
    assert!(message.contains("[todo] request slow"), "{message}");
    assert!(message.contains("did not answer in time"), "{message}");
    assert!(
        host.plugin_request_deadline().is_some(),
        "the long one still waits"
    );
}

#[test]
fn a_handler_that_raises_is_reported_and_costs_only_itself() {
    let host = host();
    eval(
        &host,
        "rb.ui.request('todo', 'toggle', {}, { on_reply = function() error('handler broke') end })
         return nil",
    );
    let error = host
        .answer_plugin_request(1, Answer::Reply(json!(1)))
        .unwrap_err()
        .to_string();
    assert!(error.contains("todo.toggle reply handler"), "{error}");
    assert!(error.contains("handler broke"), "{error}");
    assert!(host.plugin_request_deadline().is_none());
}

#[test]
fn the_call_refuses_what_it_cannot_send() {
    let host = host();
    for (call, wants) in [
        ("rb.ui.request('', 'm', {})", "must be named"),
        ("rb.ui.request('p', '', {})", "must be named"),
        ("rb.ui.request('p', 'm', { f = function() end })", "params"),
        (
            "rb.ui.request('p', 'm', {}, { timeout = 5 })",
            "unknown option \"timeout\"",
        ),
        (
            "rb.ui.request('p', 'm', {}, { timeout_ms = 0 })",
            "option timeout_ms must be an integer from 1 to 300000",
        ),
        (
            "rb.ui.request('p', 'm', {}, { session = 'yes' })",
            "option session must be a boolean",
        ),
        (
            "rb.ui.request('p', 'm', {}, { on_reply = 5 })",
            "option on_reply must be a function",
        ),
    ] {
        let error = eval_error(&host, &format!("return {call}"));
        assert!(error.contains(wants), "{call}: {error}");
    }
    assert!(
        host.take_plugin_requests().is_empty(),
        "a refused call queues nothing"
    );
    assert!(host.plugin_request_deadline().is_none());
}

#[test]
fn a_caller_that_never_waits_for_answers_is_stopped_at_the_cap() {
    let host = host();
    for _ in 0..64 {
        eval(&host, "return rb.ui.request('todo', 'poll', {})");
    }
    let error = eval_error(&host, "return rb.ui.request('todo', 'poll', {})");
    assert!(error.contains("64 requests are waiting"), "{error}");
    // An answer frees a place.
    host.answer_plugin_request(1, Answer::Reply(json!(null)))
        .unwrap();
    eval(&host, "return rb.ui.request('todo', 'poll', {})");
}
