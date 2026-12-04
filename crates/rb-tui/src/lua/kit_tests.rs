//! The UI host on the shared Lua kit: the deadline on every thread, the
//! user's file under a budget, the pinned JSON edges and the runtime path.

use super::*;
use std::time::Duration;

fn host() -> UiLuaHost {
    UiLuaHost::new().expect("UiLuaHost::new ok")
}

/// Run `work` on its own thread and fail the test, not the suite, when it
/// does not finish.
fn finishes<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the work did not finish: the deadline did not fire")
}

#[test]
fn a_coroutine_in_a_panel_renderer_hits_the_render_budget() {
    for body in [
        "coroutine.wrap(function() while true do end end)()",
        "coroutine.wrap(function() coroutine.wrap(function() while true do end end)() end)()",
        "while true do pcall(function() while true do end end) end",
    ] {
        let message = finishes(move || {
            let host = host().with_budget(UiLuaBudget {
                panel_render_ms: 50,
                ..UiLuaBudget::default()
            });
            host.lua
                .load(format!(
                    "rb.ui.panel.register('runaway', {{ render = function(_ctx) {body} end }})"
                ))
                .exec()
                .expect("register");
            host.call_panel_render(
                "panel.runaway.render",
                serde_json::json!({ "panel_id": "runaway" }),
            )
            .err()
            .map(|e| e.to_string())
        });
        let message = message.unwrap_or_else(|| panic!("{body}: the render returned Ok"));
        assert!(
            message.contains("render budget exceeded"),
            "{body}: {message}"
        );
    }
}

#[test]
fn a_test_chunk_that_never_returns_fails_the_load() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("test.lua");
    std::fs::write(&path, "while true do end").expect("write");
    let message = finishes(move || {
        let host = host().with_load_budget(Duration::from_millis(100));
        host.run_test_file(&path).err().map(|e| e.to_string())
    });
    let message = message.expect("a runaway chunk fails");
    assert!(message.contains("budget exceeded"), "{message}");
}

#[test]
fn null_in_ui_data_is_nil_and_in_plugin_facing_json_the_sentinel() {
    let host = host();
    let data = serde_json::json!({ "branch": null, "rows": [1, null, 3], "name": "x" });
    let value = json_to_lua_value(&host.lua, &data).expect("convert");
    host.lua.globals().set("snap", value).expect("set");
    host.lua
        .load(
            r#"
            assert(snap.branch == nil, "snapshot fields that are None read as nil")
            assert(snap.name == "x")
            assert(snap.rows[1] == 1 and snap.rows[3] == 3)
            local decoded = rb.json.decode('{"a":null}')
            assert(decoded.a == rb.json.null, "rb.json keeps null as the sentinel")
            "#,
        )
        .exec()
        .expect("lua");
}

#[test]
fn a_lua_value_converts_to_json_and_a_table_with_no_json_form_is_an_error() {
    let host = host();
    let ok: Value = host
        .lua
        .load("return { a = { 1, 2 }, b = rb.json.null }")
        .eval()
        .unwrap();
    assert_eq!(
        lua_value_to_json_serde(ok).unwrap(),
        serde_json::json!({ "a": [1, 2], "b": null })
    );
    let mixed: Value = host.lua.load("return { 1, 2, x = 3 }").eval().unwrap();
    assert!(lua_value_to_json_serde(mixed).is_err());
    let function: Value = host.lua.load("return { f = print }").eval().unwrap();
    assert!(lua_value_to_json_serde(function).is_err());
}

#[test]
fn user_modules_resolve_from_the_config_directory_and_the_path_is_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("lua")).unwrap();
    std::fs::write(tmp.path().join("lua/neo.lua"), "return { from = 'lua' }").unwrap();
    std::fs::write(tmp.path().join("flat.lua"), "return { from = 'flat' }").unwrap();
    std::fs::write(
        tmp.path().join("init.lua"),
        "_G.result = require('neo').from .. require('flat').from .. package.path",
    )
    .unwrap();
    let host = load(&UiLoadPlan::local(&[], tmp.path())).unwrap().host;
    let result: String = host.lua.globals().get("result").unwrap();
    assert_eq!(result, "luaflat", "and package.path is empty");
}

#[test]
fn the_ui_vm_has_the_core_namespaces_and_says_it_has_a_ui() {
    let host = host();
    host.lua
        .load("assert(rb.api_level == 1) assert(rb.has('ui')) assert(not rb.has('mcp')) assert(getmetatable('') == false)")
        .exec()
        .expect("core");
}
