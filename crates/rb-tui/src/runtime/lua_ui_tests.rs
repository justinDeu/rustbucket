//! `rb.ui.input`, `rb.ui.clipboard`, `rb.ui.notify`,
//! `rb.ui.picker`, `rb.ui.completion` and `rb.ui.on`, from the Lua call to
//! what the runtime does with it.

use super::tests::{
    TEST_BUILD, make_runtime, make_runtime_logging, make_runtime_with_client, sent,
};
use super::*;
use crate::lua::PickerItem;
use ratatui::backend::TestBackend;
use rb_client::link::memory_link;
use rb_ipc::BatchApprovalItem;

type Rig = (tempfile::TempDir, TuiRuntime);

async fn rig() -> Rig {
    let (dir, runtime, _rx) = make_runtime().await;
    (dir, runtime)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn run(runtime: &TuiRuntime, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

/// Give the shipped msg layer's claim back, so a test sees the native path
/// the layer otherwise stands in front of.
fn no_msg_layer(runtime: &TuiRuntime) {
    run(runtime, r#"require("rb.ui.msg.claim").remove()"#);
}

fn fails(runtime: &TuiRuntime, source: &str) -> String {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .expect_err(source)
        .to_string()
}

fn global<T: mlua::FromLua>(runtime: &TuiRuntime, name: &str) -> T {
    runtime.lua.raw().globals().get(name).expect(name)
}

fn overlay_ids(runtime: &TuiRuntime) -> Vec<String> {
    runtime
        .lua_ui
        .overlays
        .iter()
        .map(|o| o.spec.id.clone())
        .collect()
}

fn screen(runtime: &mut TuiRuntime, width: u16, height: u16) -> String {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            runtime.draw(frame).expect("draw ok");
        })
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn paced_prose_finishes_on_screen_without_delaying_the_real_commit() {
    let text = "abcdEFGHijklMNOP";
    for coalesced in [false, true] {
        let (_dir, mut runtime) = rig().await;
        runtime.lua_ui.freeze_clock();
        runtime.playback = Some(playback::Playback::default());
        runtime
            .handle_server_event(ServerEvent::AssistantMessageStart)
            .await
            .unwrap();
        runtime
            .handle_server_event(ServerEvent::AssistantTextDelta { text: text.into() })
            .await
            .unwrap();
        if !coalesced {
            let frame = screen(&mut runtime, 110, 30);
            assert!(frame.contains("a▏"), "{frame}");
            assert_eq!(runtime.snapshot.transcript.streaming.text, text);
            runtime.advance_clocks(48);
            let frame = screen(&mut runtime, 110, 30);
            assert!(frame.contains("abcd▏"), "{frame}");
        }
        runtime
            .handle_server_event(ServerEvent::AssistantMessageFinished {
                message: rb_ipc::TranscriptMessage::assistant_text(text),
            })
            .await
            .unwrap();
        runtime
            .handle_server_event(ServerEvent::TurnReady {
                session_id: "s-1".into(),
            })
            .await
            .unwrap();
        assert!(runtime.snapshot.transcript.streaming.text.is_empty());
        assert_eq!(runtime.snapshot.transcript.messages.len(), 1);
        let frame = screen(&mut runtime, 110, 30);
        assert!(!frame.contains("EFGH"), "{frame}");
        runtime.advance_clocks(112);
        let frame = screen(&mut runtime, 110, 30);
        assert!(
            frame.contains("abcdEFGH") && !frame.contains("MNOP"),
            "{frame}"
        );
        runtime.advance_clocks(320);
        let frame = screen(&mut runtime, 110, 30);
        assert_eq!(frame.matches(text).count(), 1, "{frame}");
        assert!(!frame.contains("MNOP▏"), "{frame}");
        assert!(runtime.playback.as_ref().unwrap().next().is_none());
    }
}

#[tokio::test]
async fn pacing_can_be_disabled_and_never_animates_loaded_history() {
    let (_dir, mut runtime) = rig().await;
    runtime.playback = Some(Default::default());
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_ipc::TranscriptMessage::assistant_text("Already saved"));
    assert!(screen(&mut runtime, 110, 30).contains("Already saved"));
    runtime
        .lua
        .registries
        .options
        .lock()
        .unwrap()
        .timing
        .smooth_streaming = false;
    runtime
        .handle_server_event(ServerEvent::AssistantTextDelta {
            text: "All at once".into(),
        })
        .await
        .unwrap();
    let frame = screen(&mut runtime, 110, 30);
    assert!(frame.contains("All at once"), "{frame}");
    assert!(runtime.playback.as_ref().unwrap().next().is_none());
}

/// What the loop does between a key and the next frame.
async fn settle(runtime: &mut TuiRuntime) {
    runtime.pump_ui_effects().await.expect("pump");
}

fn callback_ids(runtime: &TuiRuntime) -> Vec<String> {
    runtime
        .lua
        .registries
        .callbacks
        .lock()
        .unwrap()
        .ids()
        .filter(|id| id.starts_with("overlay."))
        .map(str::to_string)
        .collect()
}

// --- rb.ui.ipc --------------------------------------------------------------

#[tokio::test]
async fn ipc_send_queues_requests_the_pump_sends_in_order() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    settle(&mut runtime).await;
    // Nothing is sent at the call: the requests wait for the loop.
    run(
        &runtime,
        r#"
        rb.ui.ipc.send("ListModels")
        rb.ui.ipc.send("SetModel", { session_id = "s-1", model = "zai/glm-5" })
        "#,
    );
    assert!(
        sent(&log).await.is_empty(),
        "the requests wait for the pump"
    );
    settle(&mut runtime).await;
    let seen = sent(&log).await;
    assert_eq!(seen.len(), 2, "both arrived: {seen:?}");
    assert!(
        matches!(&seen[0], ClientRequest::ListModels { provider: None }),
        "in the order they were queued: {seen:?}"
    );
    assert!(
        matches!(
            &seen[1],
            ClientRequest::SetModel { session_id, model }
                if session_id == "s-1" && model == "zai/glm-5"
        ),
        "the payload reached the request typed: {seen:?}"
    );
}

#[tokio::test]
async fn ipc_send_refuses_unknown_names_and_wrong_payloads_at_the_call() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    settle(&mut runtime).await;
    let unknown = fails(&runtime, r#"rb.ui.ipc.send("NotARequest")"#);
    assert!(
        unknown.contains("rb.ui.ipc.send") && unknown.contains("NotARequest"),
        "{unknown}"
    );
    let bad_payload = fails(
        &runtime,
        r#"rb.ui.ipc.send("SetModel", { session_id = "s-1" })"#,
    );
    assert!(
        bad_payload.contains("rb.ui.ipc.send") && bad_payload.contains("model"),
        "{bad_payload}"
    );
    let bad_value = fails(
        &runtime,
        r#"rb.ui.ipc.send("SetModel", { session_id = 1, model = true })"#,
    );
    assert!(bad_value.contains("rb.ui.ipc.send"), "{bad_value}");
    assert!(sent(&log).await.is_empty(), "a refused call queued nothing");
    settle(&mut runtime).await;
    assert!(sent(&log).await.is_empty(), "and sent nothing");
}

// --- cooperative redraws ----------------------------------------------------

#[tokio::test]
async fn request_redraw_marks_the_next_pump_changed_only_once() {
    let (_dir, mut runtime) = rig().await;
    settle(&mut runtime).await;
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
    run(&runtime, "rb.ui.request_redraw(); rb.ui.request_redraw()");
    assert!(runtime.pump_ui_effects().await.unwrap().changed);
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
}

#[tokio::test]
async fn monotonic_ms_is_nondecreasing_and_does_not_request_a_frame() {
    let (_dir, mut runtime) = rig().await;
    settle(&mut runtime).await;
    run(
        &runtime,
        r#"
        clock_start = rb.ui.monotonic_ms()
        assert(type(clock_start) == "number" and clock_start >= 0)
        local previous = clock_start
        for _ = 1, 100 do
          local now = rb.ui.monotonic_ms()
          assert(now >= previous)
          previous = now
        end
        "#,
    );
    tokio::time::sleep(Duration::from_millis(2)).await;
    run(&runtime, "assert(rb.ui.monotonic_ms() > clock_start)");
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
}

#[tokio::test]
async fn redraw_and_clock_ignore_extra_arguments_like_other_no_argument_ui_calls() {
    let (_dir, mut runtime) = rig().await;
    settle(&mut runtime).await;
    run(
        &runtime,
        r#"
        assert(rb.ui.request_redraw({}, false, "extra") == nil)
        assert(type(rb.ui.monotonic_ms({}, false, "extra")) == "number")
        "#,
    );
    assert!(runtime.pump_ui_effects().await.unwrap().changed);
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
}

// --- rb.ui.input ------------------------------------------------------------

#[tokio::test]
async fn input_set_puts_text_in_the_box_with_the_cursor_at_its_end() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, r#"rb.ui.input.set("fix the build")"#);
    assert_eq!(
        runtime.surface.input.text, "",
        "nothing changes in Lua's own call"
    );
    settle(&mut runtime).await;
    assert_eq!(runtime.surface.input.text, "fix the build");
    assert_eq!(runtime.surface.input.cursor, 13);
}

#[tokio::test]
async fn input_set_takes_a_cursor_on_a_character_boundary() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, r#"rb.ui.input.set("héllo", 3)"#);
    settle(&mut runtime).await;
    assert_eq!(runtime.surface.input.cursor, 3);

    let inside = fails(&runtime, r#"rb.ui.input.set("é", 1)"#);
    assert!(inside.contains("character boundary"), "{inside}");
    let past = fails(&runtime, r#"rb.ui.input.set("abc", 4)"#);
    assert!(past.contains("past the end"), "{past}");
    let negative = fails(&runtime, r#"rb.ui.input.set("abc", -1)"#);
    assert!(negative.contains("negative"), "{negative}");
    assert!(inside.contains("rb.ui.input.set"), "{inside}");
}

#[tokio::test]
async fn input_get_reads_what_the_user_typed() {
    let (_dir, mut runtime) = rig().await;
    runtime.surface.input.text = "draft".into();
    runtime.surface.input.cursor = 2;
    run(
        &runtime,
        r#"
        rb.ui.win.open({
          render = function() return "m" end,
          keys = { x = function() seen = rb.ui.input.get() end },
        })
        "#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Char('x'))).await.unwrap();
    let seen: mlua::Table = global(&runtime, "seen");
    assert_eq!(seen.get::<String>("text").unwrap(), "draft");
    assert_eq!(seen.get::<usize>("cursor").unwrap(), 2);
}

#[tokio::test]
async fn a_call_sees_what_the_call_before_it_set() {
    let (_dir, runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.input.set("abc", 1)
        rb.ui.input.insert("X")
        local now = rb.ui.input.get()
        seen_text, seen_cursor = now.text, now.cursor
        "#,
    );
    assert_eq!(global::<String>(&runtime, "seen_text"), "aXbc");
    assert_eq!(global::<usize>(&runtime, "seen_cursor"), 2);
}

#[tokio::test]
async fn input_insert_goes_in_at_the_cursor() {
    let (_dir, mut runtime) = rig().await;
    runtime.surface.input.text = "hello world".into();
    runtime.surface.input.cursor = 5;
    runtime.before_lua();
    run(&runtime, r#"rb.ui.input.insert(",")"#);
    settle(&mut runtime).await;
    assert_eq!(runtime.surface.input.text, "hello, world");
    assert_eq!(runtime.surface.input.cursor, 6);
}

#[tokio::test]
async fn a_second_handler_does_not_undo_the_first() {
    // The mirror holds what the first call set when the second call runs, even
    // though no frame came between.
    let (_dir, mut runtime) = rig().await;
    run(&runtime, r#"rb.ui.input.set("first")"#);
    runtime.before_lua();
    assert_eq!(runtime.surface.input.text, "first");
    run(&runtime, r#"x = rb.ui.input.get().text"#);
    assert_eq!(global::<String>(&runtime, "x"), "first");
}

#[tokio::test]
async fn input_submit_sends_what_is_in_the_box() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    run(
        &runtime,
        r#"rb.ui.input.set("run the tests"); rb.ui.input.submit()"#,
    );
    let pumped = runtime.pump_ui_effects().await.unwrap();
    assert!(pumped.changed);
    assert_eq!(pumped.control, LoopControl::Continue);
    let requests = sent(&log).await;
    let (text, _, _) = super::tests::submitted(&requests[0]);
    assert_eq!(text, "run the tests");
    assert!(runtime.surface.input.text.is_empty());
}

#[tokio::test]
async fn input_submit_of_a_command_that_ends_the_session_ends_the_loop() {
    let (_dir, mut runtime) = rig().await;
    runtime.surface.mode = "insert".into();
    run(
        &runtime,
        r#"rb.ui.input.set("/exit"); rb.ui.input.submit()"#,
    );
    let pumped = runtime.pump_ui_effects().await.unwrap();
    assert_eq!(pumped.control, LoopControl::Exit);
}

// --- rb.ui.clipboard ------------------------------------------------------

#[tokio::test]
async fn clipboard_copy_hands_the_text_to_the_helper_and_returns_its_answer() {
    let (_dir, runtime) = rig().await;
    let copied = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = copied.clone();
    *runtime.lua.registries.clipboard.lock().unwrap() =
        crate::lua::ClipboardCopy(std::sync::Arc::new(move |text: &str| {
            seen.lock().unwrap().push(text.to_string());
            text != "refused"
        }));
    run(
        &runtime,
        r#"ok = rb.ui.clipboard.copy("hello"); no = rb.ui.clipboard.copy("refused")"#,
    );
    assert!(global::<bool>(&runtime, "ok"));
    assert!(!global::<bool>(&runtime, "no"));
    assert_eq!(*copied.lock().unwrap(), ["hello", "refused"]);
}

// --- rb.ui.open_url ---------------------------------------------------------

#[tokio::test]
async fn open_url_hands_valid_urls_to_the_opener_and_refuses_the_rest() {
    let (_dir, runtime) = rig().await;
    let opened = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = opened.clone();
    *runtime.lua.registries.url_opener.lock().unwrap() =
        crate::lua::UrlOpener(std::sync::Arc::new(move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            if url.contains("refused") {
                Err(std::io::Error::other("no display"))
            } else {
                Ok(())
            }
        }));
    run(
        &runtime,
        r#"
        ok = rb.ui.open_url("https://auth.example/authorize?state=raw%20value")
        failed = rb.ui.open_url("https://auth.example/refused")
        file = rb.ui.open_url("file:///etc/passwd")
        nohost = rb.ui.open_url("https://")
        edge = rb.ui.open_url(" https://auth.example/")
        "#,
    );
    assert_eq!(
        global::<String>(&runtime, "ok"),
        "Browser opened; complete sign-in there"
    );
    assert_eq!(
        global::<String>(&runtime, "failed"),
        "Could not open browser: no display"
    );
    for name in ["file", "nohost", "edge"] {
        let status: String = global(&runtime, name);
        assert!(
            status.starts_with("Could not open browser: "),
            "{name}: {status}"
        );
    }
    // Only the valid URLs reached the launcher, whole.
    assert_eq!(
        *opened.lock().unwrap(),
        [
            "https://auth.example/authorize?state=raw%20value",
            "https://auth.example/refused",
        ]
    );
}

// --- rb.ui.notify -----------------------------------------------------------

#[tokio::test]
async fn a_notification_shows_as_a_toast_and_goes_after_its_timeout() {
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    run(
        &runtime,
        r#"rb.ui.notify({ text = "build finished", level = "warn", timeout_ms = 300 })"#,
    );
    settle(&mut runtime).await;
    assert_eq!(runtime.lua_ui.toast_texts(), ["build finished"]);
    let shown = screen(&mut runtime, 80, 20);
    assert!(shown.contains("build finished"), "{shown}");
    assert!(
        runtime.lua_ui.next_wake().is_some(),
        "the loop wakes to take it down"
    );

    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(runtime.tick_lua_ui());
    assert!(runtime.lua_ui.toast_texts().is_empty());
    assert!(runtime.lua_ui.next_wake().is_none());
    let shown = screen(&mut runtime, 80, 20);
    assert!(!shown.contains("build finished"), "{shown}");
}

#[tokio::test]
async fn the_same_notification_again_keeps_the_one_on_screen() {
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    run(&runtime, r#"rb.ui.notify({ text = "same" })"#);
    assert!(runtime.sync_effects());
    run(&runtime, r#"rb.ui.notify({ text = "same" })"#);
    assert!(!runtime.sync_effects(), "nothing new to draw");
    assert_eq!(runtime.lua_ui.toast_texts(), ["same"]);
}

#[tokio::test]
async fn only_the_latest_toasts_stay() {
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    run(
        &runtime,
        r#"for i = 1, 8 do rb.ui.notify({ text = "n" .. i }) end"#,
    );
    settle(&mut runtime).await;
    assert_eq!(runtime.lua_ui.toast_texts(), ["n4", "n5", "n6", "n7", "n8"]);
}

#[tokio::test]
async fn a_bad_notification_is_an_error_naming_the_field() {
    let (_dir, runtime) = rig().await;
    for (source, want) in [
        (r#"rb.ui.notify({})"#, "text"),
        (r#"rb.ui.notify({ text = "" })"#, "empty"),
        (r#"rb.ui.notify({ text = "x", level = "loud" })"#, "level"),
        (
            r#"rb.ui.notify({ text = "x", timeout_ms = 0 })"#,
            "timeout_ms",
        ),
        (
            r#"rb.ui.notify({ text = "x", timeout_ms = "1" })"#,
            "timeout_ms",
        ),
        (r#"rb.ui.notify({ text = "x", desktop = 1 })"#, "desktop"),
        (r#"rb.ui.notify({ text = "x", colour = "red" })"#, "colour"),
        (r#"rb.ui.notify({ text = 5 })"#, "text"),
    ] {
        let err = fails(&runtime, source);
        assert!(
            err.contains("rb.ui.notify") && err.contains(want),
            "{source}: {err}"
        );
    }
}

fn load_notify_config(runtime: &mut TuiRuntime, dir: &std::path::Path, init: &str) {
    std::fs::write(dir.join("init.lua"), init).unwrap();
    let sources = crate::lua::test_support::sources(dir);
    let loaded = build_lua_host(dir, &sources.bundled()).unwrap();
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    runtime.lua = loaded.host;
    runtime.ui_plugins = loaded.plugins;
}

#[tokio::test]
async fn explicit_notifications_default_to_osc777_without_the_notify_plugin() {
    let (dir, mut runtime) = rig().await;
    load_notify_config(&mut runtime, dir.path(), "");
    let heard = runtime.lua_ui.listen_for_desktop_notifications();

    runtime
        .handle_server_event(pending_approval())
        .await
        .unwrap();
    settle(&mut runtime).await;
    assert!(heard.try_recv().is_err(), "automatic alerts are opt-in");

    run(
        &runtime,
        r#"rb.ui.notify({ text = "done", desktop = true })"#,
    );
    settle(&mut runtime).await;
    let bytes = String::from_utf8(heard.try_recv().unwrap()).unwrap();
    assert!(
        bytes.starts_with("\x1b]777;notify;rustbucket;done"),
        "{bytes:?}"
    );

    // A toast that asks for no desktop notification sends none.
    run(&runtime, r#"rb.ui.notify({ text = "quiet" })"#);
    settle(&mut runtime).await;
    assert!(heard.try_recv().is_err());
}

#[tokio::test]
async fn the_bundled_notify_plugin_uses_the_configured_terminal_for_events_and_notices() {
    for (method, want) in [("bell", Some(b"\x07".as_slice())), ("off", None)] {
        let (dir, mut runtime) = rig().await;
        let init = format!(
            r#"rb.plugins.setup({{ spec = {{ {{ "notify", opts = {{ terminal = "{method}" }} }} }} }})"#
        );
        load_notify_config(&mut runtime, dir.path(), &init);
        let heard = runtime.lua_ui.listen_for_desktop_notifications();
        let check = || {
            assert_eq!(
                heard.try_recv().ok().as_deref(),
                want,
                "terminal = {method}"
            );
            assert!(heard.try_recv().is_err(), "no duplicate alert");
        };
        runtime
            .handle_server_event(ServerEvent::TurnReady {
                session_id: "s-1".into(),
            })
            .await
            .unwrap();
        settle(&mut runtime).await;
        check();
        runtime
            .handle_server_event(pending_approval())
            .await
            .unwrap();
        settle(&mut runtime).await;
        check();
        run(
            &runtime,
            r#"rb.ui.notify({ text = "done", desktop = true })"#,
        );
        settle(&mut runtime).await;
        check();
    }
}

#[tokio::test]
async fn desktop_notify_emits_the_sequence_without_a_toast() {
    let (_dir, mut runtime) = rig().await;
    let heard = runtime.lua_ui.listen_for_desktop_notifications();

    run(
        &runtime,
        r#"rb.ui.desktop_notify("build done", { title = "cargo" })"#,
    );
    settle(&mut runtime).await;
    let bytes = String::from_utf8(heard.try_recv().unwrap()).unwrap();
    assert_eq!(bytes, "\x1b]777;notify;cargo;build done\x07");
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "a desktop notification draws nothing on screen"
    );

    // A bad call names itself.
    let err = fails(&runtime, r#"rb.ui.desktop_notify("")"#);
    assert!(
        err.contains("rb.ui.desktop_notify") && err.contains("empty"),
        "{err}"
    );
    let err = fails(&runtime, r#"rb.ui.desktop_notify("x", { title = 2 })"#);
    assert!(err.contains("title"), "{err}");
}

// --- the msg layer's claim on notices --------------------------------------

#[tokio::test]
async fn a_claimed_daemon_notice_reaches_the_claim_and_draws_no_toast() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        msgs = {}
        claim = rb.ui.msg_claim(function(msg) msgs[#msgs + 1] = msg end)
        "#,
    );
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "reloaded".into(),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::Error {
            message: "no provider".into(),
            code: None,
        })
        .await
        .unwrap();
    assert_eq!(
        json_global(&runtime, "msgs"),
        serde_json::json!([
            { "text": "reloaded", "level": "info", "kind": "daemon", "source": "daemon" },
            { "text": "no provider", "level": "error", "kind": "daemon", "source": "daemon" },
        ])
    );
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "the claim took the notices, so no native toast"
    );

    // Giving the claim back brings the native toast back.
    run(&runtime, "claim:remove()");
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "reloaded".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.lua_ui.toast_texts(), ["reloaded"]);
    assert_eq!(
        json_global(&runtime, "msgs").as_array().unwrap().len(),
        2,
        "the released claim hears nothing more"
    );
}

#[tokio::test]
async fn a_daemon_notice_without_a_claim_draws_the_native_toast() {
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "the daemon shut down".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.lua_ui.toast_texts(), ["the daemon shut down"]);
    let shown = screen(&mut runtime, 80, 20);
    assert!(shown.contains("the daemon shut down"), "{shown}");
}

#[tokio::test]
async fn a_failing_claim_falls_back_to_the_native_toast() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"claim = rb.ui.msg_claim(function(msg) error("broken layer") end)"#,
    );
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "reloaded".into(),
        })
        .await
        .unwrap();
    let toasts = runtime.lua_ui.toast_texts();
    assert_eq!(toasts.len(), 2, "{toasts:?}");
    assert!(
        toasts[0].starts_with("handler of rb.ui.msg_claim:") && toasts[0].contains("broken layer"),
        "the claim's failure is said once: {}",
        toasts[0]
    );
    assert_eq!(toasts[1], "reloaded", "the notice falls back to the toast");
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("broken layer")),
        "the claim's failure is a diagnostic too"
    );

    // The same failure again toasts only the notice: it is said once.
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "again".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.lua_ui.toast_texts().len(), 3);
}

#[tokio::test]
async fn a_claimed_notify_passes_the_time_it_names_and_only_that() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        msgs = {}
        rb.ui.msg_claim(function(msg) msgs[#msgs + 1] = msg end)
        rb.ui.notify({ text = "unset" })
        rb.ui.notify({ text = "four", timeout_ms = 4000 })
        rb.ui.notify({ text = "short", timeout_ms = 250 })
        "#,
    );
    settle(&mut runtime).await;
    let msgs = json_global(&runtime, "msgs");
    assert!(msgs[0].get("timeout_ms").is_none(), "{msgs}");
    assert_eq!(msgs[1]["timeout_ms"], 4000, "an explicit 4000 is honored");
    assert_eq!(msgs[2]["timeout_ms"], 250);
}

#[tokio::test]
async fn a_claimed_notify_call_and_callback_failure_reach_the_claim() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        msgs = {}
        rb.ui.msg_claim(function(msg) msgs[#msgs + 1] = msg end)
        rb.ui.notify({ text = "copied", level = "warn", desktop = true })
        rb.ui.on("resize", function() error("boom") end)
        "#,
    );
    settle(&mut runtime).await;
    runtime.terminal_resized(90, 20);
    let msgs = json_global(&runtime, "msgs");
    assert_eq!(
        msgs[0],
        serde_json::json!({
            "text": "copied", "level": "warn", "kind": "notify", "source": "host",
            "desktop": true
        })
    );
    assert_eq!(msgs[1]["level"], "error");
    assert_eq!(msgs[1]["kind"], "error");
    assert_eq!(msgs[1]["source"], "host");
    assert!(
        msgs[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("handler of resize:")
            && msgs[1]["text"].as_str().unwrap().contains("boom"),
        "{}",
        msgs[1]["text"]
    );
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "the claim took both, so no native toast and no desktop notification"
    );
}

#[tokio::test]
async fn a_host_notice_the_transcript_shows_draws_no_fallback_toast() {
    let (_dir, mut runtime) = rig().await;
    runtime.notice("queued until the turn ends");
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "the transcript line is the notice's home when no claim stands"
    );

    // With a claim, the same notice reaches it.
    run(
        &runtime,
        r#"
        msgs = {}
        rb.ui.msg_claim(function(msg) msgs[#msgs + 1] = msg end)
        "#,
    );
    let count = runtime.snapshot.transcript.messages.len();
    runtime.notice(" \n ");
    runtime.notice("queued until the turn ends");
    assert_eq!(runtime.snapshot.transcript.messages.len(), count + 1);
    assert_eq!(
        json_global(&runtime, "msgs"),
        serde_json::json!([
            { "text": "queued until the turn ends", "level": "info", "kind": "echo",
              "source": "ui" }
        ])
    );
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "a claimed host notice does not also draw the native toast"
    );
}

#[tokio::test]
async fn a_load_problem_found_before_the_loop_shows_when_it_starts() {
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    runtime
        .lua_ui
        .queue_startup_notice(lua_ui::HostNotice::load_problem(
            &crate::lua::UiLoadProblem {
                plugin: None,
                file: Some("init.lua".into()),
                message: "syntax error near 'then'".into(),
                error: true,
            },
        ));
    assert!(
        runtime.lua_ui.toast_texts().is_empty(),
        "nothing shows before the loop runs"
    );
    runtime.begin_lua_ui();
    assert_eq!(
        runtime.lua_ui.toast_texts(),
        ["syntax error near 'then'"],
        "a broken init.lua still shows its error"
    );
}

// --- overlays ------------------------------------------------------------

#[tokio::test]
async fn no_more_than_the_cap_of_overlays_open() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"for i = 1, 20 do rb.ui.picker.open({ title = "p", items = {}, on_select = function() end }) end"#,
    );
    settle(&mut runtime).await;
    assert_eq!(runtime.lua_ui.overlays.len(), crate::lua::MAX_OVERLAYS);
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("overlays are open")),
    );
    assert_eq!(callback_ids(&runtime).len(), crate::lua::MAX_OVERLAYS);
}

// --- rb.ui.picker -----------------------------------------------------------

const FRUIT: &str = r#"
    picked = nil
    cancelled = nil
    rb.ui.picker.open({
      title = "Fruit",
      items = {
        { label = "apple", detail = "red", value = { id = 1 } },
        { label = "apricot", detail = "orange", value = { id = 2 } },
        { label = "banana", detail = "yellow", value = { id = 3 }, icon = "*" },
        { label = "blueberry" },
      },
      on_select = function(item, ctx) picked = item; picked_ctx = ctx end,
      on_cancel = function(ctx) cancelled = ctx.query end,
    })
"#;

async fn typed(runtime: &mut TuiRuntime, text: &str) {
    for c in text.chars() {
        runtime.handle_key(key(KeyCode::Char(c))).await.unwrap();
    }
}

#[tokio::test]
async fn a_picker_lists_its_items_and_filters_as_the_user_types() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    for want in ["Fruit", "apple", "apricot", "banana", "blueberry", "4/4"] {
        assert!(shown.contains(want), "{want}: {shown}");
    }
    typed(&mut runtime, "ban").await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("banana"), "{shown}");
    assert!(!shown.contains("apple"), "{shown}");
    assert!(shown.contains("1/4"), "{shown}");
    assert!(shown.contains("yellow"), "the detail shows: {shown}");
}

#[tokio::test]
async fn enter_hands_the_chosen_item_to_on_select_and_closes_the_picker() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    typed(&mut runtime, "ban").await;
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert!(overlay_ids(&runtime).is_empty());
    let picked: mlua::Table = global(&runtime, "picked");
    assert_eq!(picked.get::<String>("label").unwrap(), "banana");
    assert_eq!(picked.get::<String>("detail").unwrap(), "yellow");
    assert_eq!(picked.get::<String>("icon").unwrap(), "*");
    assert_eq!(
        picked
            .get::<mlua::Table>("value")
            .unwrap()
            .get::<i64>("id")
            .unwrap(),
        3
    );
    let ctx: mlua::Table = global(&runtime, "picked_ctx");
    assert_eq!(ctx.get::<String>("query").unwrap(), "ban");
    assert!(callback_ids(&runtime).is_empty());
}

#[tokio::test]
async fn the_arrow_keys_move_the_selection() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Up)).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    let picked: mlua::Table = global(&runtime, "picked");
    assert_eq!(picked.get::<String>("label").unwrap(), "apricot");
}

#[tokio::test]
async fn arrows_cycle_only_through_matches_and_page_keys_stop_at_the_ends() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    typed(&mut runtime, "ap").await;
    for (code, index) in [
        (KeyCode::Up, Some(1)),
        (KeyCode::PageDown, Some(1)),
        (KeyCode::Down, Some(0)),
        (KeyCode::PageUp, Some(0)),
        (KeyCode::Char('z'), None),
        (KeyCode::Up, None),
        (KeyCode::Down, None),
    ] {
        runtime.handle_key(key(code)).await.unwrap();
        assert_eq!(
            runtime.lua_ui.overlays[0].selected_index(),
            index,
            "{code:?}"
        );
    }
}

#[tokio::test]
async fn the_best_fuzzy_match_comes_first() {
    let items: Vec<PickerItem> = ["src/main.rs", "docs/mail.md", "main.rs"]
        .iter()
        .map(|l| PickerItem {
            label: l.to_string(),
            detail: None,
            value: serde_json::Value::Null,
            icon: None,
            hint: None,
            section: None,
            style: None,
            columns: None,
        })
        .collect();
    let shown = lua_ui::filter_items(&items, "mainrs", true);
    // A shorter name with the letters in a row beats a longer one.
    assert_eq!(shown[0].index, 2, "{shown:?}");
    assert!(shown.iter().all(|s| s.index != 1), "{shown:?}");
}

fn worded(label: &str, detail: Option<&str>) -> PickerItem {
    PickerItem {
        label: label.to_string(),
        detail: detail.map(str::to_string),
        value: serde_json::Value::Null,
        icon: None,
        hint: None,
        section: None,
        style: None,
        columns: None,
    }
}

#[test]
fn words_match_in_any_order_over_label_and_detail() {
    let items = vec![
        worded("Fix the parser", Some("lexer notes ~/proj/api")),
        worded("Write docs", Some("parser overview ~/proj/web")),
        worded("Untitled", None),
    ];
    let kept = |q: &str| -> Vec<usize> {
        lua_ui::filter_words(&items, q)
            .iter()
            .map(|s| s.index)
            .collect()
    };
    // Every word must be present, in any order.
    assert_eq!(kept("parser fix"), vec![0]);
    assert_eq!(kept("PARSER"), vec![0, 1]);
    assert_eq!(kept("parser web"), vec![1]);
    // The words are substrings, not letters in order.
    assert!(kept("fxp").is_empty());
    // The detail is searched too.
    assert_eq!(kept("lexer"), vec![0]);
    // No words keeps everything, in list order.
    assert_eq!(kept(""), vec![0, 1, 2]);
    assert_eq!(kept("   "), vec![0, 1, 2]);
}

#[test]
fn words_highlight_the_matched_spans_of_the_label() {
    let items = vec![worded("Fix the parser", Some("api"))];
    let shown = lua_ui::filter_words(&items, "the PAR api");
    assert_eq!(shown.len(), 1);
    // "the" at 4..7 and "par" at 8..11; "api" lives in the detail only.
    assert_eq!(shown[0].positions, vec![4, 5, 6, 8, 9, 10]);
}

#[tokio::test]
async fn escape_cancels_and_on_cancel_gets_the_query() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    typed(&mut runtime, "ap").await;
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(overlay_ids(&runtime).is_empty());
    assert_eq!(global::<String>(&runtime, "cancelled"), "ap");
    assert!(global::<mlua::Value>(&runtime, "picked").is_nil());
}

#[tokio::test]
async fn closing_a_picker_from_lua_does_not_call_on_cancel() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    run(&runtime, "rb.ui.picker.close()");
    settle(&mut runtime).await;
    assert!(overlay_ids(&runtime).is_empty());
    assert!(global::<mlua::Value>(&runtime, "cancelled").is_nil());
}

#[tokio::test]
async fn backspace_and_ctrl_u_edit_the_query() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    typed(&mut runtime, "zz").await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("No matches."), "{shown}");
    // Enter on nothing does nothing.
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(overlay_ids(&runtime).len(), 1);
    runtime.handle_key(key(KeyCode::Backspace)).await.unwrap();
    runtime.handle_key(key(KeyCode::Backspace)).await.unwrap();
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("4/4"), "{shown}");
    typed(&mut runtime, "bl").await;
    runtime.handle_key(ctrl('u')).await.unwrap();
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("4/4"), "{shown}");
}

#[tokio::test]
async fn fuzzy_false_filters_by_substring() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
             title = "p", fuzzy = false, initial_query = "an",
             items = { { label = "banana" }, { label = "apricot" }, { label = "abandon" } },
             on_select = function(item) got = item.label end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    // "an" in a row: banana. Not apricot, which holds a and n apart.
    assert!(
        shown.contains("banana") && !shown.contains("apricot"),
        "{shown}"
    );
    assert!(shown.contains("abandon"), "{shown}");
}

#[tokio::test]
async fn a_multi_picker_marks_with_tab_and_gives_a_list() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
             title = "p", multi = true,
             items = { { label = "one" }, { label = "two" }, { label = "three" } },
             on_select = function(items)
               count = #items
               labels = items[1].label .. "," .. items[2].label
             end })"#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("[x] one"), "{shown}");
    assert!(shown.contains("[x] three"), "{shown}");
    assert!(shown.contains("[ ] two"), "{shown}");
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(global::<i64>(&runtime, "count"), 2);
    assert_eq!(global::<String>(&runtime, "labels"), "one,three");
}

#[tokio::test]
async fn a_multi_picker_with_nothing_marked_gives_the_highlighted_item_in_a_list() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
             title = "p", multi = true,
             items = { { label = "one" }, { label = "two" } },
             on_select = function(items) first = items[1].label; count = #items end })"#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(global::<String>(&runtime, "first"), "two");
    assert_eq!(global::<i64>(&runtime, "count"), 1);
}

const HIGHLIGHTED: &str = r#"
    heard = {}
    rb.ui.picker.open({
      title = "Theme",
      items = {
        { label = "alpha" }, { label = "beta" }, { label = "gamma" },
      },
      selected = 2,
      on_highlight = function(item, ctx)
        heard[#heard + 1] = item.label .. ":" .. ctx.query
      end,
      on_select = function(item) chosen = item.label end,
    })
"#;

fn heard(runtime: &TuiRuntime) -> Vec<String> {
    global::<mlua::Table>(runtime, "heard")
        .sequence_values::<String>()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test]
async fn on_highlight_hears_of_the_entry_the_picker_opens_on_after_a_pause() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HIGHLIGHTED);
    settle(&mut runtime).await;
    assert!(heard(&runtime).is_empty(), "not before the pause");
    assert!(runtime.lua_ui.next_wake().is_some());
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(runtime.tick_lua_ui());
    assert_eq!(
        heard(&runtime),
        ["beta:"],
        "`selected` starts the highlight"
    );
    assert!(!runtime.tick_lua_ui(), "once for an entry");
}

#[tokio::test]
async fn on_highlight_is_called_once_for_a_run_of_moves_and_not_for_a_return() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HIGHLIGHTED);
    settle(&mut runtime).await;
    runtime.expire_picker_pauses();
    assert_eq!(heard(&runtime), ["beta:"]);

    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Up)).await.unwrap();
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    assert_eq!(heard(&runtime), ["beta:"], "the pause has not run out");
    runtime.expire_picker_pauses();
    assert_eq!(
        heard(&runtime),
        ["beta:", "gamma:"],
        "one call for three moves"
    );

    // Wrap to alpha and back to gamma before the preview fires.
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Up)).await.unwrap();
    runtime.expire_picker_pauses();
    assert_eq!(heard(&runtime), ["beta:", "gamma:"]);
}

#[tokio::test]
async fn on_highlight_follows_the_filter_and_stops_when_the_picker_closes() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HIGHLIGHTED);
    settle(&mut runtime).await;
    runtime.expire_picker_pauses();
    typed(&mut runtime, "gam").await;
    runtime.expire_picker_pauses();
    assert_eq!(heard(&runtime), ["beta:", "gamma:gam"]);
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(overlay_ids(&runtime).is_empty());
    assert!(runtime.lua_ui.next_wake().is_none());
}

#[tokio::test]
async fn an_on_highlight_that_fails_is_reported_and_the_picker_goes_on() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
          title = "p", items = { { label = "a" } },
          on_highlight = function() error("no preview") end,
          on_select = function(item) chosen = item.label end,
        })"#,
    );
    settle(&mut runtime).await;
    runtime.expire_picker_pauses();
    // The id is the one `open` handed back; only that one overlay is up.
    let ids = overlay_ids(&runtime);
    assert_eq!(ids.len(), 1);
    assert!(ids[0].starts_with("picker-"), "{ids:?}");
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(global::<String>(&runtime, "chosen"), "a");
}

#[tokio::test]
async fn a_picker_at_the_top_edge_stays_short_and_leaves_the_rest_in_view() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
          title = "Compact", placement = "top", max_height = 8,
          items = { { label = "one" }, { label = "two" } },
          on_select = function() end,
        })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    let rows: Vec<&str> = shown.lines().collect();
    assert!(rows[0].contains("Compact"), "against the top edge: {shown}");
    let bottom = rows.iter().position(|r| r.contains('\u{2570}')).unwrap();
    assert!(bottom <= 7, "at most 8 rows: {shown}");
}

#[tokio::test]
async fn a_bad_placement_or_max_height_is_an_error() {
    let (_dir, runtime) = rig().await;
    for (field, want) in [
        (r#"placement = "left""#, "placement"),
        ("max_height = 2", "max_height"),
        ("selected = 0", "selected"),
    ] {
        let source = format!(
            r#"rb.ui.picker.open({{ title = "t", items = {{}}, on_select = function() end, {field} }})"#
        );
        let message = fails(&runtime, &source);
        assert!(message.contains(want), "{message}");
    }
}

#[tokio::test]
async fn an_items_function_runs_for_the_opening_query_and_again_after_a_pause() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        queries = {}
        rb.ui.picker.open({
          title = "Search", initial_query = "x",
          items = function(query)
            queries[#queries + 1] = query
            return { { label = "result for " .. query } }
          end,
          on_select = function(item) chosen = item.label end,
        })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(global::<mlua::Table>(&runtime, "queries").len().unwrap(), 1);

    typed(&mut runtime, "yz").await;
    // Typing only starts the pause: the function has not run again.
    assert_eq!(global::<mlua::Table>(&runtime, "queries").len().unwrap(), 1);
    assert!(runtime.lua_ui.next_wake().is_some());

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(runtime.tick_lua_ui());
    let queries: mlua::Table = global(&runtime, "queries");
    assert_eq!(queries.len().unwrap(), 2, "one call for both letters");
    assert_eq!(queries.get::<String>(2).unwrap(), "xyz");
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("result for xyz"), "{shown}");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(global::<String>(&runtime, "chosen"), "result for xyz");
}

#[tokio::test]
async fn an_items_function_that_fails_is_reported_and_the_picker_says_so() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({ title = "p", items = function() error("index is down") end,
                               on_select = function() end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("index is down"), "{shown}");
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("index is down"))
    );
    // Esc still closes it.
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(overlay_ids(&runtime).is_empty());
}

#[tokio::test]
async fn a_preview_draws_beside_the_list_for_the_highlighted_item() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
             title = "p",
             items = { { label = "alpha", value = "A" }, { label = "beta", value = "B" } },
             preview = function(item) previews = (previews or 0) + 1; return "preview of " .. item.value end,
             on_select = function() end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 140, 30);
    assert!(shown.contains("preview of A"), "{shown}");
    // A second frame for the same item draws from the cache.
    screen(&mut runtime, 140, 30);
    assert_eq!(global::<i64>(&runtime, "previews"), 1);
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    let shown = screen(&mut runtime, 140, 30);
    assert!(shown.contains("preview of B"), "{shown}");
    assert_eq!(global::<i64>(&runtime, "previews"), 2);
}

#[tokio::test]
async fn a_picker_on_select_may_open_another_picker() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.picker.open({
             title = "first", items = { { label = "go" } },
             on_select = function()
               second = rb.ui.picker.open({ title = "second", items = { { label = "there" } },
                                   on_select = function(item) final = item.label end })
             end })"#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    settle(&mut runtime).await;
    // The first picker closed and the one the selection opened is up.
    let ids = overlay_ids(&runtime);
    assert_eq!(ids, [global::<String>(&runtime, "second")]);
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(global::<String>(&runtime, "final"), "there");
}

#[tokio::test]
async fn pasted_text_lands_in_the_picker_query_as_one_line() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, FRUIT);
    settle(&mut runtime).await;
    runtime.handle_paste("ban\nana").await.unwrap();
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("ban ana"), "{shown}");
    assert_eq!(runtime.surface.input.text, "");
}

// --- rb.ui.picker.refresh ---------------------------------------------------

const STARS: &str = r#"
    rb.ui.picker.open({
      id = "stars",
      title = "Stars",
      items = {
        { label = "alpha", value = { id = "alpha" } },
        { label = "beta", value = { id = "beta" } },
        { label = "gamma", value = { id = "gamma" } },
      },
      on_select = function(item) picked = item.label end,
    })
"#;

/// The stars picker's state.
/// Pump and draw one frame, as the loop does between a key and the next:
/// a nodes-mode picker binds to its window when the frame paints it, which
/// is where its keys go.
async fn settle_drawn(runtime: &mut TuiRuntime) {
    runtime.pump_ui_effects().await.expect("pump");
    let _ = screen(runtime, 100, 30);
}

fn picker_of(runtime: &TuiRuntime) -> &crate::runtime::lua_ui::PickerState {
    runtime
        .lua_ui
        .overlays
        .iter()
        .find(|o| o.spec.id == "stars")
        .expect("the stars picker is open")
}

#[tokio::test]
async fn picker_refresh_keeps_the_query_and_follows_the_value_of_the_highlight() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, STARS);
    settle(&mut runtime).await;
    typed(&mut runtime, "ga").await;
    assert_eq!(picker_of(&runtime).query, "ga");
    // The list changes under the query: the answer of a fresh `ListModels`.
    // The highlighted entry is `gamma` by value, wherever the new list puts
    // it, and the query keeps filtering the new list.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "alpha-2", value = { id = "alpha" } },
          { label = "gamma-2", value = { id = "gamma" } },
          { label = "beta-2", value = { id = "beta" } },
        })
        "#,
    );
    settle(&mut runtime).await;
    let picker = picker_of(&runtime);
    assert_eq!(picker.query, "ga", "the query stays");
    let labels: Vec<&str> = picker
        .shown
        .iter()
        .map(|s| picker.items[s.index].label.as_str())
        .collect();
    assert_eq!(labels, ["gamma-2"], "the query filters the new list");
    assert_eq!(
        picker
            .selected_index()
            .map(|at| picker.items[at].label.as_str()),
        Some("gamma-2"),
        "the highlight followed the value it stood on"
    );
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("gamma-2"), "{shown}");
    assert!(!shown.contains("alpha-2"), "{shown}");
}

#[tokio::test]
async fn picker_refresh_clamps_when_the_highlighted_value_is_gone() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, STARS);
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    assert_eq!(
        picker_of(&runtime)
            .selected_index()
            .map(|at| picker_of(&runtime).items[at].label.clone()),
        Some("beta".into())
    );
    // No `beta` in what replaces the list: the highlight clamps.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "alpha", value = { id = "alpha" } },
          { label = "gamma", value = { id = "gamma" } },
        })
        "#,
    );
    settle(&mut runtime).await;
    let picker = picker_of(&runtime);
    assert_eq!(
        picker
            .selected_index()
            .map(|at| picker.items[at].label.as_str()),
        Some("gamma"),
        "the highlight clamped to the last entry"
    );
}

#[tokio::test]
async fn picker_refresh_opts_group_replaces_one_segment_of_the_list() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, STARS);
    settle(&mut runtime).await;
    // The first group refresh puts the opened list in front as the unnamed
    // group, so the named one is the tail of the list.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "delta", value = { id = "delta" } },
        }, { group = "extra" })
        "#,
    );
    settle(&mut runtime).await;
    let labels = |runtime: &TuiRuntime| -> Vec<String> {
        picker_of(runtime)
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect()
    };
    assert_eq!(labels(&runtime), ["alpha", "beta", "gamma", "delta"]);
    // A second refresh of the same group swaps only its own segment.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "epsilon", value = { id = "epsilon" } },
        }, { group = "extra" })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(labels(&runtime), ["alpha", "beta", "gamma", "epsilon"]);
    // Another group lands after the first, in the order it first came.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "zeta", value = { id = "zeta" } },
        }, { group = "after" })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(
        labels(&runtime),
        ["alpha", "beta", "gamma", "epsilon", "zeta"]
    );
    // The highlight follows its value into the group's new entry.
    typed(&mut runtime, "ep").await;
    assert_eq!(picker_of(&runtime).query, "ep");
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "epsilon-2", value = { id = "epsilon" } },
        }, { group = "extra" })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(
        picker_of(&runtime)
            .selected_index()
            .map(|at| picker_of(&runtime).items[at].label.as_str()),
        Some("epsilon-2"),
        "the highlight followed its value into the group"
    );
    // A refresh without a group replaces the whole list and dissolves the
    // groups: the next group refresh starts over from that list.
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", { { label = "only", value = { id = "only" } } })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(labels(&runtime), ["only"]);
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "eta", value = { id = "eta" } },
        }, { group = "extra" })
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(labels(&runtime), ["only", "eta"]);
    // A group name is a picker word, like a picker id.
    let stray = fails(
        &runtime,
        r#"rb.ui.picker.refresh("stars", { { label = "x" } }, { group = "Not A Word" })"#,
    );
    assert!(stray.contains("group"), "{stray}");
    run(&runtime, r#"rb.ui.picker.close("stars")"#);
}

#[tokio::test]
async fn picker_refresh_opts_selected_moves_the_highlight_where_the_caller_says() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, STARS);
    settle(&mut runtime).await;
    run(
        &runtime,
        r#"
        rb.ui.picker.refresh("stars", {
          { label = "alpha", value = { id = "alpha" } },
          { label = "beta", value = { id = "beta" } },
          { label = "gamma", value = { id = "gamma" } },
        }, { selected = 3 })
        "#,
    );
    settle(&mut runtime).await;
    let picker = picker_of(&runtime);
    assert_eq!(
        picker
            .selected_index()
            .map(|at| picker.items[at].label.as_str()),
        Some("gamma"),
        "opts.selected counts from 1"
    );
}

#[tokio::test]
async fn picker_refresh_refuses_closed_ids_query_items_and_bad_items() {
    let (_dir, mut runtime) = rig().await;
    settle(&mut runtime).await;
    let closed = fails(
        &runtime,
        r#"rb.ui.picker.refresh("stars", { { label = "x" } })"#,
    );
    assert!(closed.contains("no picker"), "{closed}");
    run(&runtime, STARS);
    settle(&mut runtime).await;
    let no_label = fails(
        &runtime,
        r#"rb.ui.picker.refresh("stars", { { value = 1 } })"#,
    );
    assert!(
        no_label.contains("label"),
        "checked the way open checks: {no_label}"
    );
    let stray = fails(
        &runtime,
        r#"rb.ui.picker.refresh("stars", { { label = "x" } }, { at = 2 })"#,
    );
    assert!(stray.contains("at"), "{stray}");
    let zero = fails(
        &runtime,
        r#"rb.ui.picker.refresh("stars", { { label = "x" } }, { selected = 0 })"#,
    );
    assert!(zero.contains("counts from 1"), "{zero}");
    // The refused calls changed nothing.
    assert_eq!(picker_of(&runtime).items.len(), 3);
    run(&runtime, r#"rb.ui.picker.close("stars")"#);
    settle(&mut runtime).await;
    let query_items = fails(
        &runtime,
        r#"
        rb.ui.picker.open({
          id = "stars",
          title = "Stars",
          items = function(query) return { { label = query } } end,
          on_select = function() end,
        })
        rb.ui.picker.refresh("stars", { { label = "x" } })
        "#,
    );
    assert!(
        query_items.contains("builds its items from the query"),
        "{query_items}"
    );
}

// --- the model picker -------------------------------------------------------

/// How many `server.event` handlers are registered: what a picker whose
/// window failed to mount must not add to.
fn server_event_handlers(runtime: &TuiRuntime) -> usize {
    runtime
        .lua
        .registries
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .count("server.event")
}

#[tokio::test]
async fn a_picker_whose_window_cannot_mount_leaves_no_listener_behind() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    seed_models(&mut runtime);
    settle(&mut runtime).await;
    // Every window slot taken, so a picker's own window cannot mount: the
    // openers of the model, provider and session pickers each listen for
    // the daemon's answers while they are open.
    run(
        &runtime,
        r#"for i = 1, 64 do
            rb.ui.win.open({ render = function() return "" end, enter = false })
        end"#,
    );
    settle(&mut runtime).await;
    let before = server_event_handlers(&runtime);
    run(
        &runtime,
        r#"for _, id in ipairs({ "model", "provider", "session" }) do
            pcall(rb.ui.pickers.open, id)
        end"#,
    );
    settle(&mut runtime).await;
    assert!(
        overlay_ids(&runtime).is_empty(),
        "no picker stayed open: {:?}",
        overlay_ids(&runtime)
    );
    assert_eq!(
        server_event_handlers(&runtime),
        before,
        "a listener stayed behind with no picker to serve it"
    );
}

#[tokio::test]
async fn the_session_picker_key_opens_on_the_context_the_view_holds_now() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.snapshot.session_id = Some("s-1".into());
    runtime.snapshot.working_dir = Some("/old".into());
    runtime.publish_input();
    run(
        &runtime,
        r#"
        seen = nil
        rb.ui.hook.set("picker.session.open", function(opts)
          seen = (opts.working_dir or "?") .. "@" .. (opts.current_session_id or "?")
        end)
        "#,
    );
    // The view moved on after the last thing Lua read: a key that opens the
    // session picker must see the new session, not the published copy of the
    // old one.
    runtime.snapshot.session_id = Some("s-2".into());
    runtime.snapshot.working_dir = Some("/new".into());
    runtime
        .dispatch_action(crate::actions::UiAction::OpenSessionPicker)
        .await
        .expect("action");
    assert_eq!(global::<String>(&runtime, "seen"), "/new@s-2");
}

#[tokio::test]
async fn a_session_switch_frees_the_fixed_picker_ids() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    seed_models(&mut runtime);
    settle(&mut runtime).await;
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle(&mut runtime).await;
    assert_eq!(overlay_ids(&runtime), ["model"]);
    // A switch to another session, however it was noticed: the pickers on
    // screen go, and the ids they held go with them.
    runtime.complete_switch(None, true).await.expect("switch");
    assert!(overlay_ids(&runtime).is_empty(), "the picker went");
    assert!(
        !callback_ids(&runtime)
            .iter()
            .any(|id| id.starts_with("overlay.model.")),
        "the id is not parked: {:?}",
        callback_ids(&runtime)
    );
    // The same picker opens again instead of being refused.
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle(&mut runtime).await;
    assert_eq!(overlay_ids(&runtime), ["model"], "the id opened again");
}

/// Where each long part of the picker context lives: the `Arc` the runtime
/// shared it as, which moves only when the part was built again.
fn picker_parts_of(runtime: &TuiRuntime) -> [usize; 2] {
    let ctx = runtime.lua.registries.picker_ctx.lock().unwrap();
    [
        std::sync::Arc::as_ptr(&ctx.model) as usize,
        std::sync::Arc::as_ptr(&ctx.provider) as usize,
    ]
}

#[tokio::test]
async fn a_keystroke_that_changes_no_list_builds_no_part_of_the_picker_context() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    seed_models(&mut runtime);
    runtime.snapshot.provider.providers = vec![rb_ipc::ProviderInfo {
        name: "zai".into(),
        description: "Z.ai".into(),
        kind: "openai-codex".into(),
        source: "catalog".into(),
        register_env_var: None,
        auth: rb_ipc::ProviderAuthStatus::NoAuth,
    }];
    // The parts are built once, with the input holding a draft of its own:
    // the input line is not part of the context.
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "a draft in the box".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    runtime.publish_input();
    settle(&mut runtime).await;
    let built = picker_parts_of(&runtime);

    // An idle keystroke, with no picker open: a plain character into the
    // input, then whatever the loop does with it.
    runtime
        .handle_key(key(KeyCode::Char('x')))
        .await
        .expect("key");
    runtime.publish_input();
    settle(&mut runtime).await;
    assert_eq!(
        picker_parts_of(&runtime),
        built,
        "no list was cloned and rebuilt"
    );

    // A model list that moved rebuilds its own part and nothing else's.
    let _ = reduce_server_event(
        &mut runtime.snapshot,
        &mut runtime.diagnostics,
        model_list(&["zai/glm-5", "zai/glm-5-air"], "glm-5"),
    );
    runtime.publish_input();
    let moved = picker_parts_of(&runtime);
    assert_ne!(moved[0], built[0], "the model part was built again");
    assert_eq!(moved[1], built[1], "the provider part stayed");

    // What the parts hold is what the pickers read: the models and the
    // providers, under their picker's id.
    run(
        &runtime,
        r#"
        seen = {}
        local watch = function(id)
          rb.ui.hook.set("picker." .. id .. ".open", function(opts)
            seen[id] = {
              #(opts.models or {}), tostring(opts.current), tostring(opts.context_window),
              #(opts.providers or {}), tostring(opts.providers and opts.providers[1].name),
            }
          end)
        end
        watch("model"); watch("provider")
        rb.ui.pickers.open("model")
        rb.ui.pickers.open("provider")
        model_seen = table.concat(seen.model, "|")
        provider_seen = table.concat(seen.provider, "|")
        "#,
    );
    assert_eq!(
        global::<String>(&runtime, "model_seen"),
        "2|glm-5|200000|0|nil",
        "the model part is the model picker's own opts"
    );
    assert_eq!(
        global::<String>(&runtime, "provider_seen"),
        "0|zai|nil|1|zai",
        "the provider part is the provider picker's own opts"
    );
}

/// Seed the session's cached model aggregate, as a snapshot carries it.
fn seed_models(runtime: &mut TuiRuntime) {
    runtime.snapshot.model.models = vec!["zai/glm-5".into(), "openai/gpt-6".into()];
    // `current` is the bare model name, the daemon's spelling.
    runtime.snapshot.model.current = Some("glm-5".into());
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.model.context_window = Some(200000);
    runtime.publish_input();
}

fn model_list(models: &[&str], current: &str) -> ServerEvent {
    ServerEvent::ModelList {
        provider: "all".into(),
        models: models.iter().map(|m| m.to_string()).collect(),
        current: current.into(),
        source: rb_ipc::ModelListSource::Configured,
        context_window: Some(200000),
        details: Default::default(),
    }
}

#[tokio::test]
async fn the_model_picker_opens_on_the_cache_and_refreshes_from_the_answer() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    seed_models(&mut runtime);
    settle_drawn(&mut runtime).await;
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle_drawn(&mut runtime).await;
    // The cached aggregate draws at once: the provider before each model,
    // the current one marked and highlighted, its context window beside it.
    let shown = screen(&mut runtime, 100, 30);
    for want in ["Models", "● zai", "glm-5", "200k", "gpt-6"] {
        assert!(shown.contains(want), "{want}: {shown}");
    }
    assert!(
        sent(&log)
            .await
            .iter()
            .any(|r| matches!(r, ClientRequest::ListModels { provider: None })),
        "the fresh aggregate was asked for"
    );
    // The answer lands as a refresh in place: the query stays and keeps
    // filtering, the new entry shows, and the highlight follows the value.
    typed(&mut runtime, "glm").await;
    runtime
        .handle_server_event(model_list(
            &["zai/glm-5", "zai/glm-5-air", "openai/gpt-6"],
            "glm-5",
        ))
        .await
        .unwrap();
    settle_drawn(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("glm-5-air"), "{shown}");
    assert!(!shown.contains("gpt-6"), "the query still filters: {shown}");
    let picker = runtime
        .lua_ui
        .overlays
        .iter()
        .find(|o| o.spec.id == "model")
        .expect("the model picker is open");
    assert_eq!(picker.query, "glm", "the query stayed");
    assert!(
        matches!(
            picker
                .selected_index()
                .map(|at| picker.items[at].label.as_str()),
            Some("zai/glm-5")
        ),
        "the highlight stayed on the current model"
    );
}

#[tokio::test]
async fn enter_in_the_model_picker_sets_the_qualified_model_and_esc_closes_quietly() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    seed_models(&mut runtime);
    settle_drawn(&mut runtime).await;
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle_drawn(&mut runtime).await;
    // The highlight starts on the session's model; Enter sends SetModel
    // with the provider-qualified id and closes the picker with its window.
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    settle_drawn(&mut runtime).await;
    let seen = sent(&log).await;
    assert!(
        seen.iter().any(|r| matches!(
            r,
            ClientRequest::SetModel { session_id, model }
                if session_id == "s-1" && model == "zai/glm-5"
        )),
        "SetModel went out qualified: {seen:?}"
    );
    assert!(
        !overlay_ids(&runtime).iter().any(|id| id == "model"),
        "the picker closed"
    );
    assert!(!screen(&mut runtime, 100, 30).contains("Models"));
    // Again (an open runs the opener every time, so it asks for the list
    // again), and Esc closes with no request at all.
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle_drawn(&mut runtime).await;
    let before = sent(&log).await.len();
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    settle_drawn(&mut runtime).await;
    assert!(
        !overlay_ids(&runtime).iter().any(|id| id == "model"),
        "the picker closed"
    );
    assert_eq!(sent(&log).await.len(), before, "Esc asked for nothing");
}

#[tokio::test]
async fn an_empty_model_answer_closes_the_picker_with_the_providers_hint() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    settle_drawn(&mut runtime).await;
    run(&runtime, r#"rb.ui.pickers.open("model")"#);
    settle_drawn(&mut runtime).await;
    runtime
        .handle_server_event(model_list(&[], "glm-5"))
        .await
        .unwrap();
    settle_drawn(&mut runtime).await;
    assert!(
        !overlay_ids(&runtime).iter().any(|id| id == "model"),
        "the picker closed on the empty answer"
    );
    let drawn = screen(&mut runtime, 100, 30);
    assert!(
        drawn.contains("No registered providers"),
        "the hint shows:\n{drawn}"
    );
    assert_eq!(sent(&log).await.len(), 1, "only the ListModels went out");
}

// --- rb.ui.pickers.open's context -------------------------------------------

#[tokio::test]
async fn pickers_open_fills_the_opts_from_the_session_and_the_caller_wins() {
    let (_dir, mut runtime) = rig().await;
    // The shipped opener is the chain's built-in (pickers/model.lua), under
    // the hooks. A capturing hook answers before it.
    run(
        &runtime,
        r#"
        rb.ui.hook.set("picker.model.open", function(vm, ctx)
          seen = vm
          return { kind = "text", text = "opened" }
        end)
        "#,
    );
    runtime.snapshot.session_id = Some("s-9".into());
    runtime.snapshot.working_dir = Some("/work".into());
    runtime.snapshot.model.models = vec!["zai/glm-5".into(), "openai/gpt-6".into()];
    runtime.snapshot.model.current = Some("zai/glm-5".into());
    runtime.snapshot.model.context_window = Some(200000);
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.model.details = [(
        "zai/glm-5".to_string(),
        rb_ipc::ModelDetail {
            context_window: Some(200000),
            input_per_mtok: Some(0.6),
            output_per_mtok: Some(2.2),
            reasoning: true,
            vision: false,
        },
    )]
    .into();
    runtime.publish_input();
    // The caller's `current` wins over the session's, and its own keys pass
    // through untouched; the rest is what the host filled.
    run(
        &runtime,
        r#"rb.ui.pickers.open("model", { current = "mine", extra = true })"#,
    );
    let seen: mlua::Table = global(&runtime, "seen");
    assert_eq!(seen.get::<String>("session_id").unwrap(), "s-9");
    assert_eq!(seen.get::<String>("working_dir").unwrap(), "/work");
    assert_eq!(
        seen.get::<String>("current").unwrap(),
        "mine",
        "the caller's key wins"
    );
    assert!(
        seen.get::<bool>("extra").unwrap(),
        "the caller's own keys pass through"
    );
    let models: Vec<String> = seen.get("models").unwrap();
    assert_eq!(models, ["zai/glm-5", "openai/gpt-6"]);
    assert_eq!(seen.get::<i64>("context_window").unwrap(), 200000);
    assert_eq!(seen.get::<String>("current_provider").unwrap(), "zai");
    let details: mlua::Table = seen.get("details").unwrap();
    let glm: mlua::Table = details.get("zai/glm-5").unwrap();
    assert_eq!(glm.get::<i64>("context_window").unwrap(), 200000);
    assert_eq!(glm.get::<f64>("input_per_mtok").unwrap(), 0.6);
    assert!(glm.get::<bool>("reasoning").unwrap());
}

#[tokio::test]
async fn pickers_open_fills_the_provider_opts_from_the_session() {
    let (_dir, mut runtime) = rig().await;
    // As with the model picker: a capturing hook answers above the shipped
    // opener, so the fill is what is under test.
    run(
        &runtime,
        r#"
        rb.ui.hook.set("picker.provider.open", function(vm, ctx)
          seen = vm
          return { kind = "text", text = "opened" }
        end)
        "#,
    );
    runtime.snapshot.session_id = Some("s-9".into());
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.provider.providers = vec![
        rb_ipc::ProviderInfo {
            name: "zai".into(),
            description: "Z.ai GLM".into(),
            kind: "openai-compat".into(),
            source: "lua".into(),
            register_env_var: Some("ZAI_API_KEY".into()),
            auth: rb_ipc::ProviderAuthStatus::EnvKey {
                var: "ZAI_API_KEY".into(),
                present: true,
                check: rb_ipc::KeyCheck::NotApplicable,
            },
        },
        rb_ipc::ProviderInfo {
            name: "codex".into(),
            description: "ChatGPT".into(),
            kind: "openai-codex".into(),
            source: "catalog".into(),
            register_env_var: None,
            auth: rb_ipc::ProviderAuthStatus::NotRegistered {
                register_hint: "sign in".into(),
            },
        },
    ];
    runtime.publish_input();
    run(
        &runtime,
        r#"rb.ui.pickers.open("provider", { current = "mine" })"#,
    );
    let seen: mlua::Table = global(&runtime, "seen");
    assert_eq!(seen.get::<String>("session_id").unwrap(), "s-9");
    assert_eq!(
        seen.get::<String>("current").unwrap(),
        "mine",
        "the caller's key wins"
    );
    let providers: Vec<mlua::Table> = seen.get("providers").unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[0].get::<String>("name").unwrap(), "zai");
    assert_eq!(
        providers[0].get::<String>("register_env_var").unwrap(),
        "ZAI_API_KEY"
    );
    let auth: mlua::Table = providers[0].get("auth").unwrap();
    assert_eq!(auth.get::<String>("kind").unwrap(), "env_key");
    assert!(auth.get::<bool>("present").unwrap());
    let codex_auth: mlua::Table = providers[1].get("auth").unwrap();
    assert_eq!(codex_auth.get::<String>("kind").unwrap(), "not_registered");
    assert_eq!(
        codex_auth.get::<String>("register_hint").unwrap(),
        "sign in"
    );
}

#[tokio::test]
async fn a_bad_picker_spec_is_an_error() {
    let (_dir, runtime) = rig().await;
    for (source, want) in [
        (r#"rb.ui.picker.open({})"#, "title"),
        (
            r#"rb.ui.picker.open({ title = "t", on_select = function() end })"#,
            "items",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = {} })"#,
            "on_select",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = { { detail = "x" } }, on_select = function() end })"#,
            "label",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = { "x" }, on_select = function() end })"#,
            "item 1",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = { { label = "x", size = 1 } }, on_select = function() end })"#,
            "size",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = {}, on_select = function() end, multi = "yes" })"#,
            "multi",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = 5, on_select = function() end })"#,
            "list",
        ),
        (
            r#"rb.ui.picker.open({ title = "t", items = {}, on_select = function() end, other = 1 })"#,
            "other",
        ),
    ] {
        let err = fails(&runtime, source);
        assert!(err.contains(want), "{source}: {err}");
    }
    assert!(callback_ids(&runtime).is_empty());
}

#[tokio::test]
async fn a_picker_refuses_a_list_past_the_cap() {
    let (_dir, runtime) = rig().await;
    let err = fails(
        &runtime,
        r#"local items = {}
           for i = 1, 10001 do items[i] = { label = "x" } end
           rb.ui.picker.open({ title = "t", items = items, on_select = function() end })"#,
    );
    assert!(err.contains("10000"), "{err}");
}

// --- rb.ui.completion -------------------------------------------------------

#[tokio::test]
async fn a_command_completes_its_argument_from_a_lua_source() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        asked = {}
        rb.ui.completion.register("fruits", function(prefix, ctx)
          asked[#asked + 1] = prefix .. "|" .. ctx.command .. "|" .. ctx.arg_index .. "|" .. table.concat(ctx.args, ",")
          return { "apple", "apricot", "banana" }
        end)
        rb.ui.command.register("eat", {
          description = "eat a fruit",
          args = { { name = "first", complete = "fruits" }, { name = "second", complete = "fruits" } },
          run = function() end,
        })
        "#,
    );
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/eat ap".into();
    runtime.surface.input.cursor = 7;
    assert_eq!(runtime.compute_autocomplete_matches(), ["apple", "apricot"]);
    let asked: mlua::Table = global(&runtime, "asked");
    assert_eq!(asked.get::<String>(1).unwrap(), "ap|eat|1|");

    // The same question again, as the popup asks at every frame, is answered
    // from the last answer.
    runtime.compute_autocomplete_matches();
    assert_eq!(global::<mlua::Table>(&runtime, "asked").len().unwrap(), 1);

    // The second argument sees the first.
    runtime.surface.input.text = "/eat apple b".into();
    runtime.surface.input.cursor = 12;
    assert_eq!(runtime.compute_autocomplete_matches(), ["banana"]);
    let asked: mlua::Table = global(&runtime, "asked");
    assert_eq!(asked.get::<String>(2).unwrap(), "b|eat|2|apple");
}

#[tokio::test]
async fn a_completion_source_that_fails_gives_nothing_and_is_reported() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.completion.register("broken", function() error("no index") end)
        rb.ui.command.register("lookup", {
          args = { { name = "what", complete = "broken" } },
          run = function() end,
        })
        "#,
    );
    runtime.surface.input.text = "/lookup x".into();
    runtime.surface.input.cursor = 9;
    assert!(runtime.compute_autocomplete_matches().is_empty());
    settle(&mut runtime).await;
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("no index"))
    );
}

#[tokio::test]
async fn registering_a_source_twice_replaces_it_and_over_a_built_in_is_refused() {
    let (_dir, runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.completion.register("mine", function() return {} end)"#,
    );
    // The same owner registering again is an update, not a conflict.
    run(
        &runtime,
        r#"rb.ui.completion.register("mine", function() return {} end)"#,
    );
    for built_in in ["themes", "layouts", "modes", "providers"] {
        let err = fails(
            &runtime,
            &format!(r#"rb.ui.completion.register("{built_in}", function() return {{}} end)"#),
        );
        assert!(err.contains("built-in"), "{err}");
    }
    let bad = fails(
        &runtime,
        r#"rb.ui.completion.register("Bad Name", function() end)"#,
    );
    assert!(bad.contains("source name"), "{bad}");
}

// --- rb.ui.on ---------------------------------------------------------------

fn pending_approval() -> ServerEvent {
    ServerEvent::BatchApprovalRequested {
        session_id: "s-1".into(),
        items: vec![BatchApprovalItem {
            tool_use_id: None,
            grants: None,
            cwd: None,
            approval_id: "ap-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "cmd": "ls" }),
            reason: "needs approval".into(),
            mode: "regular".into(),
            matched_rules: vec!["rule.ask-shell".into()],
            has_preview: false,
            preview: None,
            choices: Vec::new(),
            editable: None,
            served: false,
            auto_review: None,
        }],
        held_allow: vec![],
    }
}

fn json_global(runtime: &TuiRuntime, name: &str) -> serde_json::Value {
    let value: mlua::Value = global(runtime, name);
    rb_lua::json::from_lua(&value).unwrap()
}

#[tokio::test]
async fn ui_ready_fires_once_for_each_vm_when_the_loop_starts() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "n = 0; rb.ui.on('ui.ready', function(ctx) n = n + 1; ev = ctx.event end)",
    );
    assert_eq!(global::<i64>(&runtime, "n"), 0, "the loop has not started");
    runtime.begin_lua_ui();
    runtime.begin_lua_ui();
    assert_eq!(global::<i64>(&runtime, "n"), 1);
    assert_eq!(global::<String>(&runtime, "ev"), "ui.ready");

    // A VM built again has not heard it.
    let fresh = UiLuaHost::new().unwrap();
    fresh.load_stdlib().unwrap();
    fresh
        .raw()
        .load("n = 0; rb.ui.on('ui.ready', function() n = n + 1 end)")
        .exec()
        .unwrap();
    runtime.lua = fresh;
    runtime.lua_host_replaced();
    assert_eq!(global::<i64>(&runtime, "n"), 1);
}

#[tokio::test]
async fn message_added_carries_the_index_and_the_message() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.on('message.added', function(ctx) seen = { index = ctx.index, role = ctx.message.role } end)",
    );
    runtime
        .handle_server_event(ServerEvent::MessageAdded {
            message: rb_ipc::TranscriptMessage::user_text("hi"),
        })
        .await
        .unwrap();
    let seen = json_global(&runtime, "seen");
    assert_eq!(seen["index"], 0);
    assert_eq!(seen["role"], "User");
}

#[tokio::test]
async fn session_opened_says_whether_the_session_was_attached() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.on('session.opened', function(ctx) seen = { id = ctx.session_id, attached = ctx.attached } end)",
    );
    runtime
        .handle_server_event(ServerEvent::SessionOpened {
            earlier: 0,
            session_id: "s-9".into(),
            messages: Vec::new(),
            permission_mode: "regular".into(),
            mode_stamp: None,
            usage_total: Default::default(),
            last_context_tokens: 0,
            session_cost: None,
            working_dir: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_window: None,
            config_paths: Vec::new(),
            plugins: None,
            project: None,
        })
        .await
        .unwrap();
    let seen = json_global(&runtime, "seen");
    assert_eq!(seen, serde_json::json!({ "id": "s-9", "attached": false }));
}

#[tokio::test]
async fn approval_requested_lists_the_items() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.on('approval.requested', function(ctx) seen = ctx.items end)",
    );
    runtime
        .handle_server_event(pending_approval())
        .await
        .unwrap();
    let seen = json_global(&runtime, "seen");
    assert_eq!(seen[0]["tool"], "shell");
    assert_eq!(seen[0]["input"]["cmd"], "ls");
    assert_eq!(seen[0]["approval_id"], "ap-1");
}

#[tokio::test]
async fn server_event_needs_types_and_hears_only_those_listed() {
    let (_dir, mut runtime) = rig().await;
    let err = fails(&runtime, "rb.ui.on('server.event', function() end)");
    assert!(err.contains("types"), "{err}");
    let err = fails(
        &runtime,
        "rb.ui.on('message.added', function() end, { types = { 'Info' } })",
    );
    assert!(err.contains("server.event only"), "{err}");

    run(
        &runtime,
        r#"
        heard = {}
        rb.ui.on('server.event', function(ctx)
          heard[#heard + 1] = ctx.type .. ":" .. tostring(ctx.payload.message)
        end, { types = { 'Info' } })
        "#,
    );
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "one".into(),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::Error {
            message: "two".into(),
            code: None,
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::AssistantMessageStart)
        .await
        .unwrap();
    assert_eq!(
        json_global(&runtime, "heard"),
        serde_json::json!(["Info:one"])
    );
}

#[tokio::test]
async fn a_server_event_with_no_fields_is_heard_when_named() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.on('server.event', function(ctx) seen = ctx.type end, { types = { 'AssistantMessageStart' } })",
    );
    runtime
        .handle_server_event(ServerEvent::AssistantMessageStart)
        .await
        .unwrap();
    assert_eq!(global::<String>(&runtime, "seen"), "AssistantMessageStart");
}

#[tokio::test]
async fn notice_carries_the_text_the_level_and_where_it_came_from() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "heard = {}; rb.ui.on('notice', function(ctx) heard[#heard + 1] = ctx.source .. ':' .. ctx.level .. ':' .. ctx.text end)",
    );
    runtime.notice("from the ui");
    runtime.failure("Could not restart: disconnected");
    runtime.warning("turn interrupted");
    assert_eq!(
        runtime
            .lua
            .eval_json(r#"return rb.ui.msg.history({ level = "error" })[1].text"#)
            .unwrap(),
        "Could not restart: disconnected"
    );
    runtime
        .handle_server_event(ServerEvent::Error {
            message: "from the daemon".into(),
            code: None,
        })
        .await
        .unwrap();
    assert_eq!(
        json_global(&runtime, "heard"),
        serde_json::json!([
            "ui:info:from the ui",
            "ui:error:Could not restart: disconnected",
            "ui:warn:turn interrupted",
            "daemon:error:from the daemon"
        ])
    );
}

#[tokio::test]
async fn mode_changed_names_both_modes() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "heard = {}; rb.ui.on('mode.changed', function(ctx) heard[#heard + 1] = ctx.from .. '>' .. ctx.to end)",
    );
    runtime.surface.mode = "insert".into();
    runtime.observe_lua_events();
    assert_eq!(
        global::<mlua::Table>(&runtime, "heard").len().unwrap(),
        0,
        "the first look sets the baseline"
    );
    runtime.surface.mode = "normal".into();
    runtime.observe_lua_events();
    runtime.observe_lua_events();
    assert_eq!(
        json_global(&runtime, "heard"),
        serde_json::json!(["insert>normal"])
    );
}

#[tokio::test]
async fn turn_started_and_finished_report_how_it_ended_and_how_long_it_took() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        heard = {}
        rb.ui.on('turn.started', function(ctx) heard[#heard + 1] = 'start:' .. ctx.session_id end)
        rb.ui.on('turn.finished', function(ctx)
          heard[#heard + 1] = 'end:' .. ctx.stop_reason
          took = ctx.duration_ms
        end)
        "#,
    );
    runtime.observe_lua_events();
    super::tests::simulate_turn_in_progress(&mut runtime);
    runtime.observe_lua_events();
    tokio::time::sleep(Duration::from_millis(15)).await;
    runtime
        .handle_server_event(ServerEvent::TurnCancelled {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    runtime.surface.waiting_since = None;
    runtime.snapshot.transcript.streaming.waiting = false;
    runtime.snapshot.transcript.streaming.tools_executing = false;
    runtime.observe_lua_events();
    assert_eq!(
        json_global(&runtime, "heard"),
        serde_json::json!(["start:s-1", "end:cancelled"])
    );
    assert!(global::<i64>(&runtime, "took") >= 10);
}

#[tokio::test]
async fn resize_and_focus_events_carry_their_fields() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.on('resize', function(ctx) size = ctx.width .. 'x' .. ctx.height end)
        rb.ui.on('focus', function(ctx) focus = ctx.focused end)
        "#,
    );
    runtime.terminal_resized(120, 40);
    assert_eq!(global::<String>(&runtime, "size"), "120x40");
    runtime.terminal_focus_changed(false);
    assert!(!global::<bool>(&runtime, "focus"));
    runtime.terminal_focus_changed(true);
    assert!(global::<bool>(&runtime, "focus"));
}

#[tokio::test]
async fn handlers_run_in_priority_order_then_registration_order() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        order = {}
        rb.ui.on('resize', function() order[#order + 1] = 'late' end, { priority = 90 })
        rb.ui.on('resize', function() order[#order + 1] = 'first-default' end)
        rb.ui.on('resize', function() order[#order + 1] = 'early' end, { priority = 10 })
        rb.ui.on('resize', function() order[#order + 1] = 'second-default' end)
        "#,
    );
    runtime.terminal_resized(80, 24);
    assert_eq!(
        json_global(&runtime, "order"),
        serde_json::json!(["early", "first-default", "second-default", "late"])
    );
}

#[tokio::test]
async fn a_handler_can_be_removed_by_its_handle_or_by_off() {
    let (_dir, mut runtime) = rig().await;
    // A bundled plugin may hold handlers of its own (the `todo` plugin's).
    let mut bundled = callback_ids_of(&runtime, "event.");
    bundled.sort();
    run(
        &runtime,
        r#"
        n = 0
        a = rb.ui.on('resize', function() n = n + 1 end)
        b = rb.ui.on('resize', function() n = n + 10 end)
        id_a = a.id
        "#,
    );
    runtime.terminal_resized(1, 1);
    assert_eq!(global::<i64>(&runtime, "n"), 11);
    run(&runtime, "a:remove()");
    runtime.terminal_resized(1, 1);
    assert_eq!(global::<i64>(&runtime, "n"), 21);
    run(&runtime, "rb.ui.off(b)");
    runtime.terminal_resized(1, 1);
    assert_eq!(global::<i64>(&runtime, "n"), 21);
    assert!(global::<String>(&runtime, "id_a").starts_with("ui-hook-"));
    let mut left = callback_ids_of(&runtime, "event.");
    left.sort();
    assert_eq!(left, bundled);
    let err = fails(&runtime, "rb.ui.off({})");
    assert!(err.contains("handle"), "{err}");
}

fn callback_ids_of(runtime: &TuiRuntime, prefix: &str) -> Vec<String> {
    runtime
        .lua
        .registries
        .callbacks
        .lock()
        .unwrap()
        .ids()
        .filter(|id| id.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn a_handler_that_fails_costs_only_itself_and_is_reported_once() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        ok = 0
        rb.ui.on('resize', function() error("handler broke") end, { priority = 1 })
        rb.ui.on('resize', function() ok = ok + 1 end)
        "#,
    );
    for _ in 0..3 {
        runtime.terminal_resized(80, 24);
    }
    assert_eq!(global::<i64>(&runtime, "ok"), 3);
    let found = runtime
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.message.contains("handler broke"))
        .count();
    assert_eq!(found, 1);
}

#[tokio::test]
async fn a_handler_that_never_returns_is_stopped() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua = UiLuaHost::new()
        .unwrap()
        .with_budget(crate::lua::UiLuaBudget {
            command_callback_ms: 50,
            ..Default::default()
        });
    run(
        &runtime,
        "rb.ui.on('resize', function() while true do end end)",
    );
    runtime.terminal_resized(80, 24);
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("budget")),
        "{:?}",
        runtime.diagnostics.all()
    );
}

#[tokio::test]
async fn an_unknown_event_name_is_an_error_naming_it() {
    let (_dir, runtime) = rig().await;
    let err = fails(&runtime, "rb.ui.on('turn.begun', function() end)");
    assert!(
        err.contains("turn.begun") && err.contains("rb.ui.on"),
        "{err}"
    );
    let err = fails(&runtime, "rb.ui.on('resize', function() end, { prio = 1 })");
    assert!(err.contains("prio"), "{err}");
}

#[tokio::test]
async fn a_handler_may_use_the_ui_it_hears_about() {
    // A handler opens a toast: the effect is taken up with the next pass.
    let (_dir, mut runtime) = rig().await;
    no_msg_layer(&runtime);
    run(
        &runtime,
        "rb.ui.on('approval.requested', function() rb.ui.notify({ text = 'approval waiting' }) end)",
    );
    runtime
        .handle_server_event(pending_approval())
        .await
        .unwrap();
    settle(&mut runtime).await;
    assert_eq!(runtime.lua_ui.toast_texts(), ["approval waiting"]);
}

#[tokio::test]
async fn rb_has_reports_dictation_and_the_ui() {
    let (_dir, runtime) = rig().await;
    run(
        &runtime,
        r#"has_dictation = rb.has("dictation"); has_ui = rb.has("ui")"#,
    );
    assert!(global::<bool>(&runtime, "has_dictation"));
    assert!(global::<bool>(&runtime, "has_ui"));
}

// --- who a failure belongs to -------------------------------------------------

fn run_as(runtime: &TuiRuntime, plugin: &str, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .set_name(rb_lua::attribution::chunk::bundled(plugin, "ui.lua"))
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

fn sources_of(runtime: &TuiRuntime, containing: &str) -> Vec<Option<String>> {
    runtime
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.message.contains(containing))
        .map(|d| d.source.clone())
        .collect()
}

#[tokio::test]
async fn failures_of_a_picker_are_reported_under_the_plugin_that_opened_it() {
    let (_dir, mut runtime) = rig().await;
    run_as(
        &runtime,
        "owned",
        r#"rb.ui.picker.open({
          title = "p",
          items = function() error("items broke") end,
          on_select = function() end,
        })"#,
    );
    settle(&mut runtime).await;
    run_as(
        &runtime,
        "other",
        r#"rb.ui.picker.open({
          title = "q",
          items = { { label = "one" } },
          on_select = function() error("select broke") end,
          preview = function() error("preview broke") end,
        })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 100, 30);
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        sources_of(&runtime, "items broke"),
        [Some("plugin:owned".to_string())]
    );
    for what in ["select broke", "preview broke"] {
        assert_eq!(
            sources_of(&runtime, what),
            [Some("plugin:other".to_string())],
            "{what}: {:?}",
            runtime.diagnostics.all()
        );
    }
}

#[tokio::test]
async fn a_picker_refused_at_the_cap_is_named_as_a_picker_under_its_opener() {
    let (_dir, mut runtime) = rig().await;
    run_as(
        &runtime,
        "owned",
        &format!(
            r#"for _ = 1, {} do
              rb.ui.picker.open({{ title = "p", items = {{}}, on_select = function() end }})
            end"#,
            crate::lua::MAX_OVERLAYS + 1
        ),
    );
    settle(&mut runtime).await;
    let refused: Vec<_> = runtime
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.message.contains("were open already") || d.message.contains("open already"))
        .map(|d| (d.message.clone(), d.source.clone()))
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].0.starts_with("rb.ui.picker.open"), "{refused:?}");
    assert!(refused[0].1.as_deref() == Some("plugin:owned"));
}

#[tokio::test]
async fn a_failing_completion_source_is_reported_under_the_plugin_that_registered_it() {
    let (_dir, mut runtime) = rig().await;
    run_as(
        &runtime,
        "owned",
        r#"
        rb.ui.completion.register("broken", function() error("no index") end)
        rb.ui.command.register("lookup", {
          args = { { name = "what", complete = "broken" } },
          run = function() end,
        })
        "#,
    );
    runtime.surface.input.text = "/lookup x".into();
    runtime.surface.input.cursor = 9;
    runtime.compute_autocomplete_matches();
    settle(&mut runtime).await;
    assert_eq!(
        sources_of(&runtime, "no index"),
        [Some("plugin:owned".to_string())]
    );
}

#[tokio::test]
async fn server_events_are_not_serialized_unless_a_handler_listed_them() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.on('server.event', function() end, { types = { 'TurnReady' } })",
    );
    // A payload that would panic if anything walked it.
    struct Walked;
    impl serde::Serialize for Walked {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            panic!("the payload was serialized");
        }
    }
    #[derive(serde::Serialize)]
    enum Probe {
        Unit,
        Newtype(Walked),
        Tuple(Walked, Walked),
        Struct { _field: Walked },
    }
    assert_eq!(crate::lua::variant_name(&Probe::Unit), Some("Unit"));
    assert_eq!(
        crate::lua::variant_name(&Probe::Newtype(Walked)),
        Some("Newtype")
    );
    assert_eq!(
        crate::lua::variant_name(&Probe::Tuple(Walked, Walked)),
        Some("Tuple")
    );
    assert_eq!(
        crate::lua::variant_name(&Probe::Struct { _field: Walked }),
        Some("Struct")
    );
    assert_eq!(crate::lua::variant_name(&"not an enum"), None);
    assert_eq!(crate::lua::variant_name(&7u8), None);

    // The real event type: the names come out as serde writes them.
    assert_eq!(
        crate::lua::variant_name(&ServerEvent::AssistantMessageStart),
        Some("AssistantMessageStart")
    );
    assert_eq!(
        crate::lua::variant_name(&ServerEvent::Info {
            message: "m".into()
        }),
        Some("Info")
    );
    runtime
        .handle_server_event(ServerEvent::Info {
            message: "dropped".into(),
        })
        .await
        .unwrap();
}

// --- rb.ui.action -----------------------------------------------------------

#[tokio::test]
async fn a_registered_action_runs_by_name_and_a_built_in_one_too() {
    let (_dir, mut runtime) = rig().await;
    runtime.surface.input.text = "to clear".into();
    runtime.surface.input.cursor = 8;
    run_as(
        &runtime,
        "owned",
        r#"
        ran = 0
        rb.ui.action.register("demo.hello", function(ctx) ran = ran + 1 end, { description = "say hello" })
        "#,
    );
    run(&runtime, r#"rb.ui.action.run("demo.hello")"#);
    assert_eq!(global::<i64>(&runtime, "ran"), 0, "it runs after the call");
    settle(&mut runtime).await;
    assert_eq!(global::<i64>(&runtime, "ran"), 1);

    run(&runtime, r#"rb.ui.action.run("input.clear")"#);
    settle(&mut runtime).await;
    assert_eq!(runtime.surface.input.text, "");
}

#[tokio::test]
async fn a_window_key_can_name_a_registered_action() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        ran = false
        rb.ui.action.register("demo.key", function() ran = true end)
        rb.ui.win.open({ render = function() return "m" end, keys = { k = "demo.key" } })
        "#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(key(KeyCode::Char('k'))).await.unwrap();
    assert!(global::<bool>(&runtime, "ran"));
}

#[tokio::test]
async fn the_action_list_has_built_ins_and_registered_actions_by_name() {
    let (_dir, runtime) = rig().await;
    run_as(
        &runtime,
        "owned",
        r#"rb.ui.action.register("demo.hello", function() end, { description = "say hello" })"#,
    );
    run(
        &runtime,
        r#"
        rows = {}
        for _, a in ipairs(rb.ui.action.list()) do
          rows[a.name] = a.owner .. "|" .. a.description
        end
        "#,
    );
    let rows: mlua::Table = global(&runtime, "rows");
    assert_eq!(
        rows.get::<String>("demo.hello").unwrap(),
        "plugin:owned|say hello"
    );
    assert_eq!(rows.get::<String>("input.clear").unwrap(), "host|");
    assert_eq!(rows.get::<String>("approval.respond").unwrap(), "host|");
    assert_eq!(rows.get::<String>("show_help").unwrap(), "host|");
}

#[tokio::test]
async fn actions_refuse_built_in_names_bad_names_and_unknown_runs() {
    let (_dir, runtime) = rig().await;
    let err = fails(
        &runtime,
        r#"rb.ui.action.register("input.clear", function() end)"#,
    );
    assert!(err.contains("built-in"), "{err}");
    let err = fails(
        &runtime,
        r#"rb.ui.action.register("mode.mine", function() end)"#,
    );
    assert!(err.contains("built-in"), "{err}");
    let err = fails(
        &runtime,
        r#"rb.ui.action.register("Bad Name", function() end)"#,
    );
    assert!(err.contains("must match"), "{err}");
    run(&runtime, r#"rb.ui.action.register("mine", function() end)"#);
    // The same owner registering again is an update, not a conflict.
    run(&runtime, r#"rb.ui.action.register("mine", function() end)"#);
    let err = fails(&runtime, r#"rb.ui.action.run("nothing.here")"#);
    assert!(err.contains("no action named"), "{err}");
}

#[tokio::test]
async fn an_action_that_runs_itself_is_cut_off_and_reported() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        spins = 0
        rb.ui.action.register("loop.me", function()
          spins = spins + 1
          rb.ui.action.run("loop.me")
        end)
        rb.ui.action.run("loop.me")
        "#,
    );
    settle(&mut runtime).await;
    let spins = global::<i64>(&runtime, "spins");
    assert!((1..=100).contains(&spins), "{spins}");
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("ran from one another")),
        "{:?}",
        runtime.diagnostics.all()
    );
}

#[tokio::test]
async fn picker_presentation_is_shared_validated_and_keeps_identity() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.picker.configure({border='none', title='row', padding=2, width=60, height=15, top=25, margin=1, dim_backdrop=true,
            query_prefix='Find ', show_help=false, show_icons=false, show_details=false})
        rb.ui.picker.open({title='Custom selection', items={
            {label='first', value=11, icon='ICON', detail='DETAIL'},
            {label='second', value=22}}, on_select=function(item) picked=item.value end})
    "#,
    );
    settle(&mut runtime).await;
    let text = screen(&mut runtime, 80, 30);
    assert!(text.lines().nth(7).unwrap().contains("Custom selection"));
    assert!(text.contains("Custom selection") && text.contains("Find "));
    assert!(!text.contains("ICON") && !text.contains("DETAIL"));
    assert!(!text.contains("enter choose"));
    assert!(fails(&runtime, "rb.ui.picker.configure({padding=-1})").contains("padding"));
    assert_eq!(runtime.lua.picker_presentation().border, "none");
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    settle(&mut runtime).await;
    assert_eq!(global::<i64>(&runtime, "picked"), 22);
}

#[tokio::test]
async fn a_picker_presentation_override_wins_and_configure_resets() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.picker.configure({border='none', title='hidden'})
        rb.ui.picker.open({title='Override title', presentation={title='row'},
            items={{label='choice', value='id'}}, on_select=function() end})
    "#,
    );
    settle(&mut runtime).await;
    assert!(screen(&mut runtime, 80, 30).contains("Override title"));
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    run(&runtime, "rb.ui.picker.configure({})");
    assert_eq!(runtime.lua.picker_presentation().border, "rounded");
}

#[tokio::test]
async fn picker_empty_inner_width_has_no_cursor() {
    let (_dir, mut runtime) = rig().await;
    // The cursor the screen has with no picker open: the picker adds none.
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 20)).unwrap();
    let (_, baseline) = super::inspection::observe(|| {
        terminal
            .draw(|frame| {
                runtime.draw(frame).expect("draw ok");
            })
            .unwrap();
    });
    run(
        &runtime,
        "rb.ui.picker.open({title='t', items={{label='a'}}, on_select=function() end})",
    );
    settle(&mut runtime).await;
    for query_border in ["native", "none"] {
        for (width, padding) in [(1, 0), (2, 0), (4, 1), (10, 8)] {
            run(
                &runtime,
                &format!(
                    "rb.ui.picker.configure({{width={width},height=15,padding={padding},query_border='{query_border}'}})"
                ),
            );
            let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 20)).unwrap();
            let (_, observation) = super::inspection::observe(|| {
                terminal
                    .draw(|frame| {
                        runtime.draw(frame).expect("draw ok");
                    })
                    .unwrap();
            });
            assert_eq!(
                format!("{:?}", observation.cursor),
                format!("{:?}", baseline.cursor),
                "width={width}, padding={padding}"
            );
        }
    }
}

#[tokio::test]
async fn picker_query_chrome_is_atomic_inherited_and_one_row() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        "rb.ui.picker.configure({query_border='none', styles={query='ui.picker.item.selected'}})",
    );
    assert!(
        fails(&runtime, "rb.ui.picker.configure({query_border='boxed'})").contains("query_border")
    );
    assert!(
        fails(
            &runtime,
            "rb.ui.picker.configure({query_border='native',styles={query=''}})"
        )
        .contains("styles")
    );
    assert_eq!(runtime.lua.picker_presentation().query_border, "none");
    run(
        &runtime,
        "rb.ui.picker.open({title='test',presentation={title='row'},items={},on_select=function() end})",
    );
    settle(&mut runtime).await;
    let picker = &runtime.lua_ui.overlays[0];
    let presentation = picker.spec.presentation.as_ref().unwrap();
    assert_eq!(presentation.query_border, "none");
    assert_eq!(
        presentation.styles.get("query").unwrap(),
        "ui.picker.item.selected"
    );
    run(&runtime, "rb.ui.picker.close()");
    for (border, query_y, list_y) in [("none", 5, 7), ("native", 5, 7)] {
        run(
            &runtime,
            &format!(
                "rb.ui.picker.configure({{width=40,height=12,padding=1,query_border='{border}',styles={{query='ui.picker.item.selected'}}}})"
            ),
        );
        run(
            &runtime,
            "rb.ui.picker.open({title='test', items={{label='model'}}, on_select=function() end})",
        );
        settle(&mut runtime).await;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal
            .draw(|frame| {
                runtime.draw_lua_ui(frame, frame.area());
                // The layer proposes its cursor; a frame's end places it.
                super::inspection::settle_cursor(frame, runtime.cursor_holder());
            })
            .unwrap();
        assert_eq!(terminal.get_cursor_position().unwrap().y, query_y);
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String {
            (0..60u16)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        };
        // The count rides the query line, which stays one row.
        assert!(
            row(query_y).contains("1/1"),
            "the count is on the query row: {}",
            row(query_y)
        );
        assert!(
            row(list_y).contains("model"),
            "the list starts below: {}",
            row(list_y)
        );
        assert_eq!(
            buffer[(30, query_y)].bg,
            runtime
                .picker_styles(&runtime.lua.picker_presentation())
                .query
                .bg
                .unwrap_or(ratatui::style::Color::Reset)
        );
        run(&runtime, "rb.ui.picker.close()");
        settle(&mut runtime).await;
    }
}

// --- rb.ui.request_redraw_after ---------------------------------------------

#[tokio::test]
async fn a_timed_redraw_request_wakes_the_loop_once() {
    let (_dir, mut runtime) = rig().await;
    assert!(runtime.lua_ui.next_wake().is_none());
    run(&runtime, "rb.ui.request_redraw_after(60)");
    settle(&mut runtime).await;
    assert!(
        runtime.lua_ui.next_wake().is_some(),
        "the loop wakes for the frame"
    );
    assert!(!runtime.tick_lua_ui(), "not due yet");

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(runtime.tick_lua_ui(), "the frame was asked for");
    assert!(runtime.lua_ui.next_wake().is_none(), "and only once");
    assert!(!runtime.tick_lua_ui());
}

// --- rb.ui.ipc.send claim_error ---------------------------------------------

fn eval(runtime: &TuiRuntime, source: &str) -> serde_json::Value {
    runtime.lua.eval_json(source).expect(source)
}

/// The last transcript line the client holds, as text.
fn last_line(runtime: &TuiRuntime) -> String {
    runtime
        .snapshot
        .transcript
        .messages
        .last()
        .map(|m| format!("{m:?}"))
        .unwrap_or_default()
}

async fn error_event(runtime: &mut TuiRuntime, message: &str) {
    runtime
        .handle_server_event(ServerEvent::Error {
            message: message.into(),
            code: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_claimed_error_goes_to_its_function_and_stays_out_of_the_transcript() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    run(
        &runtime,
        r#"
        claimed = {}
        rb.ui.ipc.send("DeleteSession", { session_id = "s-9" },
          { claim_error = function(message) claimed[#claimed + 1] = message end })
        "#,
    );
    settle(&mut runtime).await;
    assert!(matches!(
        sent(&log).await.last(),
        Some(ClientRequest::DeleteSession { session_id }) if session_id == "s-9"
    ));
    let before = runtime.snapshot.transcript.messages.len();
    error_event(&mut runtime, "turn is running").await;
    assert_eq!(
        runtime.snapshot.transcript.messages.len(),
        before,
        "the error is not in the transcript"
    );
    assert_eq!(
        eval(&runtime, "return claimed"),
        serde_json::json!(["turn is running"])
    );
    // The claim answers once: the next error is the transcript's.
    error_event(&mut runtime, "something else").await;
    assert!(last_line(&runtime).contains("something else"));
    assert_eq!(eval(&runtime, "return #claimed"), serde_json::json!(1));
}

#[tokio::test]
async fn a_tree_turn_list_releases_its_claim_before_the_next_operation() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    run(
        &runtime,
        r#"rb.ui.ipc.send("ListTurns", { session_id = "s-1" }, { claim_error = function() end })"#,
    );
    settle(&mut runtime).await;
    runtime
        .handle_server_event(ServerEvent::TurnList {
            session_id: "s-1".into(),
            revision: 1,
            turns: vec![],
            branches: Vec::new(),
            snapshot_refusal: None,
        })
        .await
        .unwrap();
    error_event(&mut runtime, "fork refused").await;
    assert!(last_line(&runtime).contains("fork refused"));
}

#[tokio::test]
async fn the_matching_reply_releases_a_claim_and_stays_out_of_the_transcript() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    run(
        &runtime,
        r#"
        claimed = {}
        rb.ui.ipc.send("DeleteSession", { session_id = "s-9" },
          { claim_error = function(message) claimed[#claimed + 1] = message end })
        "#,
    );
    settle(&mut runtime).await;
    let status = runtime.snapshot.daemon.status.clone();
    runtime
        .handle_server_event(ServerEvent::SessionDeleted {
            session_id: "s-9".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        runtime.snapshot.daemon.status, status,
        "the reply is the caller's: the reducer never saw it"
    );
    error_event(&mut runtime, "unrelated").await;
    assert!(last_line(&runtime).contains("unrelated"));
    assert_eq!(eval(&runtime, "return #claimed"), serde_json::json!(0));
}

#[tokio::test]
async fn an_error_with_no_claim_out_is_left_alone() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    // A request sent without a claim claims nothing.
    run(
        &runtime,
        r#"rb.ui.ipc.send("DeleteSession", { session_id = "s-9" })"#,
    );
    settle(&mut runtime).await;
    error_event(&mut runtime, "turn is running").await;
    assert!(last_line(&runtime).contains("turn is running"));
}

#[tokio::test]
async fn one_claim_stands_per_request_name_and_a_wrong_option_is_refused() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    run(
        &runtime,
        r#"
        first, second = 0, 0
        rb.ui.ipc.send("ExportSession", { session_id = "a", format = "markdown" },
          { claim_error = function() first = first + 1 end })
        rb.ui.ipc.send("ExportSession", { session_id = "b", format = "markdown" },
          { claim_error = function() second = second + 1 end })
        "#,
    );
    settle(&mut runtime).await;
    error_event(&mut runtime, "disk full").await;
    assert_eq!(eval(&runtime, "return first"), serde_json::json!(0));
    assert_eq!(eval(&runtime, "return second"), serde_json::json!(1));
    let bad = fails(
        &runtime,
        r#"rb.ui.ipc.send("ListModels", nil, { claim_errors = function() end })"#,
    );
    assert!(bad.contains("claim_errors"), "{bad}");
    let bad = fails(
        &runtime,
        r#"rb.ui.ipc.send("ListModels", nil, { claim_error = 3 })"#,
    );
    assert!(bad.contains("claim_error"), "{bad}");
}

// --- rb.ui.session.resume ---------------------------------------------------

#[tokio::test]
async fn a_saved_search_hit_pages_back_to_its_id_and_never_substitutes_another_turn() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.input.text = "draft".into();
    let last = TranscriptMessage::user_text("a later prompt");
    let mut desired = TranscriptMessage::assistant_text("old answer");
    desired.id = "old-reply".into();
    runtime.snapshot.transcript.messages = vec![last.clone()];
    runtime.snapshot.transcript.earlier = 1;
    run(&runtime, r#"rb.ui.session.resume("s-1", "old-reply")"#);
    settle(&mut runtime).await;
    assert!(runtime.lua_ui.earlier.reply.is_some());
    assert!(runtime.surface.transcript_cursor.is_none());
    runtime
        .earlier_answered(Ok(vec![ServerEvent::TranscriptPage {
            session_id: "s-1".into(),
            before: last.id,
            messages: vec![desired],
            earlier: 0,
            missing: false,
        }]))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.transcript_cursor.as_deref(),
        Some("old-reply")
    );
    assert_eq!(
        runtime.surface.pending_cursor_visibility.as_deref(),
        Some("old-reply")
    );
    assert_eq!(runtime.surface.input.text, "draft");
    run(&runtime, r#"rb.ui.session.resume("s-1", "deleted")"#);
    settle(&mut runtime).await;
    assert!(runtime.surface.transcript_cursor.is_none());
    assert!(runtime.surface.pending_cursor_visibility.is_none());
    assert!(runtime.lua_ui.earlier.reply.is_none());
}

#[tokio::test]
async fn session_resume_queues_and_the_loop_opens_the_session() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    let daemon_side = super::tests::refusing_daemon(daemon);
    run(&runtime, r#"rb.ui.session.resume("s-gone")"#);
    tokio::time::timeout(Duration::from_secs(2), settle(&mut runtime))
        .await
        .expect("the refusal ends the wait");
    drop(runtime);
    let seen = daemon_side.await.unwrap();
    assert!(
        seen.iter().any(|r| matches!(
            r,
            ClientRequest::OpenSession { resume, .. } if resume.as_deref() == Some("s-gone")
        )),
        "{seen:?}"
    );
}

#[tokio::test]
async fn session_resume_refuses_an_empty_id() {
    let (_dir, runtime) = rig().await;
    let message = fails(&runtime, r#"rb.ui.session.resume("")"#);
    assert!(message.contains("rb.ui.session.resume"), "{message}");
}

#[tokio::test]
async fn a_picker_key_gets_the_highlighted_item_in_its_ctx() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.picker.open({ title = "Fruit", items = {
            { label = "apple", value = 1 }, { label = "banana", value = 2 } },
          keys = { ["<C-x>"] = function(ctx) seen = ctx.item and ctx.item.label end },
          on_select = function() end })
        "#,
    );
    settle(&mut runtime).await;
    runtime.handle_key(ctrl('x')).await.unwrap();
    assert_eq!(global::<String>(&runtime, "seen"), "apple");
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(ctrl('x')).await.unwrap();
    assert_eq!(global::<String>(&runtime, "seen"), "banana");
    // With nothing listed there is no item.
    typed(&mut runtime, "zz").await;
    run(&runtime, "seen = nil");
    runtime.handle_key(ctrl('x')).await.unwrap();
    assert!(global::<mlua::Value>(&runtime, "seen").is_nil());
}

/// Esc on the startup picker of `--resume --dangerous` drops the flag: it
/// was for a pick, and a later session must not inherit it.
#[tokio::test]
async fn dismissing_the_startup_picker_drops_the_launch_flag() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.launch_wait = LaunchWait::Picker(None);
    runtime.lua.open_builtin_picker("session").unwrap();
    settle(&mut runtime).await;
    assert_eq!(overlay_ids(&runtime), ["session"]);

    runtime
        .picker_key(
            0,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .unwrap();
    assert!(overlay_ids(&runtime).is_empty());
    assert_eq!(runtime.launch_wait, LaunchWait::None);
}

#[tokio::test]
async fn a_picker_column_names_where_it_starts_in_the_label() {
    let (_dir, runtime) = rig().await;
    let ok = runtime
        .lua
        .eval_json(
            r#"
            local id = rb.ui.picker.open({
              id = "cols", title = "T",
              items = { { label = "zai/glm-5", columns = {
                { text = "zai", label_from = 0 }, { text = "glm-5", label_from = 4 },
              } } },
              on_select = function() end,
            })
            return type(id) == "string"
            "#,
        )
        .expect("a column may say where it starts in the label");
    assert_eq!(ok, serde_json::json!(true));
    let failed = runtime
        .lua
        .eval_json(
            r#"
            local ok, err = pcall(rb.ui.picker.open, {
              id = "bad", title = "T",
              items = { { label = "x", columns = { { text = "x", label_from = -1 } } } },
              on_select = function() end,
            })
            return not ok and tostring(err):find("label_from", 1, true) ~= nil
            "#,
        )
        .expect("the bad column raises inside the script");
    assert_eq!(failed, serde_json::json!(true));
}
