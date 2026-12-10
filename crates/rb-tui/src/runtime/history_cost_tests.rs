//! Warm, incrementally grown history and failure-aware cold replay probes.

use super::frame_cost_tests::{
    counts, draw, install_error_probe, load_records, session, setting, settle, summary, total_rows,
    validate_frame,
};
use super::tests::{make_runtime, simulate_turn_in_progress};
use super::*;
use ratatui::backend::TestBackend;
use rb_ipc::TranscriptMessage;

const SCENARIOS: &[&str] = &[
    "grown_typing",
    "grown_append",
    "grown_rewind",
    "grown_streaming_typing",
    "grown_search_typing",
    "grown_search_mode_typing",
    "grown_lua_action",
    "grown_lua_command",
    "grown_navigation",
    "grown_status_update",
];

fn scenarios(raw: Option<&str>) -> Result<Vec<&'static str>, &'static str> {
    let Some(raw) = raw else {
        return Ok(SCENARIOS.to_vec());
    };
    if raw.len() > 1024 {
        return Err("scenario list exceeds 1024 bytes");
    }
    let mut result = Vec::new();
    for name in raw.split(',') {
        let name = SCENARIOS
            .iter()
            .copied()
            .find(|s| *s == name.trim())
            .ok_or("unknown or empty growth scenario")?;
        if result.contains(&name) {
            return Err("duplicate growth scenario");
        }
        result.push(name);
    }
    Ok(result)
}

fn setup_scenario(runtime: &mut TuiRuntime, scenario: &str) {
    runtime.surface.mode = "insert".into();
    if scenario == "grown_search_typing" {
        runtime.surface.search_query = Some("cache".into());
    }
    if scenario == "grown_search_mode_typing" {
        runtime.surface.mode = "search".into();
    }
    if matches!(scenario, "grown_lua_action" | "grown_lua_command") {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("test.lua");
        std::fs::write(
            &config,
            r#"
            _rb_growth_calls = 0
            local function callback(ctx)
                assert(type(ctx.state) == 'table')
                _rb_growth_calls = _rb_growth_calls + 1
                return nil
            end
            rb.ui.action.register('bench.growth', callback)
            rb.ui.keymap.set('insert', '<F12>', 'bench.growth')
            rb.ui.command.register('bench-growth', { run = callback })
            return true
        "#,
        )
        .expect("benchmark config write failed");
        assert!(
            runtime.lua.run_test_file(&config).is_ok(),
            "benchmark callback registration failed"
        );
    }
}

// Reset only bounded local input outside the measured handler. Runtime, Lua VM,
// transcript/render caches, callback counter and streaming tail persist per run.
fn prepare_sample(runtime: &mut TuiRuntime, scenario: &str) {
    runtime.surface.input.text = "bounded input".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    if scenario == "grown_search_mode_typing" {
        runtime.surface.search_input = "cach".into();
    }
}

// Warm a removable tail outside the timer so every sample really truncates caches.
async fn prepare_rewind(
    runtime: &mut TuiRuntime,
    terminal: &mut ratatui::Terminal<TestBackend>,
    scenario: &str,
) {
    if scenario != "grown_rewind" {
        return;
    }
    for _ in 0..2 {
        assert!(
            runtime
                .handle_server_event(ServerEvent::MessageAdded {
                    message: TranscriptMessage::user_text("growth removable tail\n".repeat(20)),
                })
                .await
                .is_ok(),
            "rewind setup event failed"
        );
    }
    runtime.surface.search_query = Some("growth removable tail".into());
    draw(terminal, runtime);
    validate_frame(runtime);
    assert!(
        !runtime.surface.search_matches.is_empty(),
        "rewind search was not warmed"
    );
    runtime.surface.transcript_cursor = Some("growth-stale-cursor".into());
}

enum ExpectedMutation {
    Append {
        before: usize,
        message: TranscriptMessage,
    },
    Rewind(Vec<TranscriptMessage>),
}

// Event allocation and expected-history copies are fixture work, never handler work.
fn prepare_event(
    runtime: &TuiRuntime,
    scenario: &str,
    sample: usize,
) -> (Option<ServerEvent>, Option<ExpectedMutation>) {
    match scenario {
        "grown_append" => {
            let before = runtime.snapshot.transcript.messages.len();
            let message = TranscriptMessage::user_text(format!("growth append {sample}"));
            (
                Some(ServerEvent::MessageAdded {
                    message: message.clone(),
                }),
                Some(ExpectedMutation::Append { before, message }),
            )
        }
        "grown_rewind" => {
            let before = &runtime.snapshot.transcript.messages;
            let retained = before[..before.len() - 2].to_vec();
            (
                Some(ServerEvent::SessionRewound {
                    earlier: 0,
                    session_id: runtime
                        .snapshot
                        .session_id
                        .clone()
                        .unwrap_or_else(|| "s-1".into()),
                    revision: (sample as u64 + 1) << 32,
                    removed_messages: 2,
                    messages: retained.clone(),
                    permission_mode: "plan".into(),
                    mode_stamp: None,
                    usage_total: Default::default(),
                    last_context_tokens: 0,
                    session_cost: None,
                    provider: "bench".into(),
                    model: "bench".into(),
                    reasoning_effort: None,
                    context_window: None,
                    code: None,
                    notice: None,
                }),
                Some(ExpectedMutation::Rewind(retained)),
            )
        }
        _ => (None, None),
    }
}

fn validate_mutation(runtime: &TuiRuntime, expected: Option<&ExpectedMutation>) {
    let messages = &runtime.snapshot.transcript.messages;
    match expected {
        Some(ExpectedMutation::Append { before, message }) => {
            assert_eq!(messages.len(), before + 1);
            assert!(messages.last() == Some(message), "append was not reduced");
        }
        Some(ExpectedMutation::Rewind(retained)) => {
            // Production appends a notice to the replaced transcript.
            assert_eq!(messages.len(), retained.len() + 1);
            assert!(
                messages[..retained.len()] == *retained,
                "rewind retained history differs"
            );
        }
        None => {}
    }
}

async fn operate(
    runtime: &mut TuiRuntime,
    scenario: &str,
    sample: usize,
    event: Option<ServerEvent>,
) {
    match scenario {
        "grown_append" | "grown_rewind" => {
            runtime
                .handle_server_event(event.expect("prepared mutation event"))
                .await
                .unwrap();
        }
        "grown_lua_action" => {
            runtime
                .handle_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE))
                .await
                .unwrap();
        }
        "grown_lua_command" => {
            runtime
                .dispatch_action(UiAction::Command {
                    line: "/bench-growth".into(),
                })
                .await
                .unwrap();
        }
        "grown_navigation" => {
            runtime
                .dispatch_action(UiAction::TranscriptCursorTo {
                    last: !sample.is_multiple_of(2),
                })
                .await
                .unwrap();
        }
        "grown_status_update" => {
            runtime
                .handle_server_event(ServerEvent::StatusChanged {
                    status: rb_schema::status::StatusSnapshot {
                        model: format!("bench-model-{sample}"),
                        ..Default::default()
                    },
                })
                .await
                .unwrap();
        }
        _ => {
            if scenario == "grown_streaming_typing" {
                runtime
                    .handle_server_event(ServerEvent::AssistantTextDelta {
                        text: "entry ".into(),
                    })
                    .await
                    .unwrap();
            }
            let c = if scenario == "grown_search_mode_typing" {
                'e'
            } else {
                'x'
            };
            runtime
                .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .await
                .unwrap();
        }
    }
}

fn validate_operation(runtime: &TuiRuntime, scenario: &str, sample: usize) {
    match scenario {
        "grown_lua_action" | "grown_lua_command" => {
            // Both production paths can swallow callback errors: diagnostics alone
            // cannot prove success. Increment only at the callback's successful end.
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return _rb_growth_calls")
                    .unwrap()
                    .as_u64(),
                Some(sample as u64 + 1),
                "callback did not complete"
            );
        }
        "grown_append" => {
            assert!(
                runtime.surface.input.text == "bounded input",
                "append changed composer"
            );
        }
        "grown_rewind" => {
            assert!(
                runtime.surface.transcript_cursor.is_none(),
                "rewind cursor is stale"
            );
            assert!(
                runtime.surface.search_query.is_none(),
                "rewind query is stale"
            );
            assert!(
                runtime.surface.search_matches.is_empty(),
                "rewind matches are stale"
            );
            assert!(
                runtime.surface.input.text == "bounded input",
                "remote rewind changed composer"
            );
        }
        "grown_search_mode_typing" => {
            assert!(
                runtime.surface.search_input == "cache",
                "live query did not change"
            );
            assert!(
                runtime.surface.input.text == "bounded input",
                "search key entered composer"
            );
            let expected = rb_client::view::search::find_search_matches(
                &runtime.snapshot.transcript.messages,
                "cache",
            );
            assert!(
                runtime.surface.search_matches == expected,
                "live search matches are stale"
            );
        }
        "grown_navigation" => {
            let (position, count) = runtime.transcript_nav_position();
            assert!(count > 0);
            assert_eq!(
                position,
                Some(if sample.is_multiple_of(2) { 1 } else { count })
            );
            let items = runtime.transcript_item_map();
            let entry = &items[if sample.is_multiple_of(2) {
                0
            } else {
                count - 1
            }];
            let panel = &runtime.surface.panel_state["transcript"];
            let total = panel["total_rows"].as_u64().unwrap();
            let height = panel["viewport_height"].as_u64().unwrap().min(total);
            let offset = runtime
                .surface
                .scroll_offsets
                .get("transcript")
                .copied()
                .unwrap_or(0) as u64;
            let top = total.saturating_sub(height + offset);
            let start = entry["start_row"].as_u64().unwrap();
            let end = entry["end_row"].as_u64().unwrap();
            assert!(start < top + height && end > top, "cursor item not visible");
        }
        "grown_status_update" => {
            assert!(
                runtime.snapshot.status.model == format!("bench-model-{sample}"),
                "status was not reduced"
            );
        }
        _ => {
            assert!(
                runtime.surface.input.text == "bounded inputx",
                "key was not inserted"
            );
            if scenario == "grown_search_typing" {
                assert!(
                    runtime.surface.search_query.as_deref() == Some("cache"),
                    "committed query changed"
                );
            }
        }
    }
}

fn prefix_lengths(raw: Option<&str>, available: usize) -> Result<Vec<usize>, &'static str> {
    let lengths = match raw {
        Some(raw) => counts(raw)?,
        None => vec![available],
    };
    let mut seen = BTreeSet::new();
    if lengths
        .iter()
        .any(|&n| n == 0 || n > available || !seen.insert(n))
    {
        return Err("prefixes must be unique, nonzero and within the transcript");
    }
    Ok(lengths)
}

fn workloads() -> Vec<(&'static str, Vec<TranscriptMessage>)> {
    let requested = std::env::var("RB_GROWTH_COST_COUNTS").ok();
    if let Some(path) = std::env::var_os("RB_GROWTH_COST_LOG") {
        let file = std::fs::File::open(path).expect("cannot open replay fixture");
        let messages = load_records(std::io::BufReader::new(file)).unwrap();
        prefix_lengths(requested.as_deref(), messages.len())
            .unwrap()
            .into_iter()
            .map(|n| ("log_prefix", messages[..n].to_vec()))
            .collect()
    } else {
        let requested = requested.as_deref().unwrap_or("30,450,4500");
        let lengths = counts(requested).expect("invalid message counts");
        let largest = *lengths.iter().max().unwrap();
        let mut messages = session(largest.div_ceil(3));
        for (index, message) in messages.iter_mut().enumerate() {
            message.id = format!("growth-fixture-{index}");
            message.created_at = 0;
        }
        prefix_lengths(Some(requested), messages.len())
            .unwrap()
            .into_iter()
            .map(|n| ("synthetic", messages[..n].to_vec()))
            .collect()
    }
}

fn fixture_sha256(messages: &[TranscriptMessage]) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(messages).expect("fixture serialization failed");
    format!("{:x}", Sha256::digest(bytes))
}

async fn grow(
    runtime: &mut TuiRuntime,
    terminal: &mut ratatui::Terminal<TestBackend>,
    messages: &[TranscriptMessage],
    batch_size: usize,
) {
    assert!(batch_size > 0);
    for batch in messages.chunks(batch_size) {
        for message in batch {
            assert!(
                runtime
                    .handle_server_event(ServerEvent::MessageAdded {
                        message: message.clone(),
                    })
                    .await
                    .is_ok(),
                "history event failed"
            );
        }
        draw(terminal, runtime);
        settle(terminal, runtime);
        validate_frame(runtime);
    }
    assert!(
        runtime.snapshot.transcript.messages == messages,
        "growth changed transcript data"
    );
}

#[tokio::test]
#[ignore = "manual incremental-history benchmark; no render budget overrides"]
async fn ui_history_growth_cost() {
    let samples = setting("RB_GROWTH_COST_SAMPLES", 10);
    let repetitions = setting("RB_GROWTH_COST_REPETITIONS", 1);
    let batch_size = setting("RB_GROWTH_COST_BATCH", 128);
    let width = u16::try_from(setting("RB_GROWTH_COST_WIDTH", 120)).unwrap();
    let height = u16::try_from(setting("RB_GROWTH_COST_HEIGHT", 40)).unwrap();
    let selected = scenarios(std::env::var("RB_GROWTH_COST_SCENARIOS").ok().as_deref()).unwrap();
    for (workload, messages) in workloads() {
        let fixture_sha256 = fixture_sha256(&messages);
        for repetition in 0..repetitions {
            for &scenario in &selected {
                let (_dir, mut runtime, _rx) = make_runtime().await;
                install_error_probe(&runtime);
                let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                grow(&mut runtime, &mut terminal, &messages, batch_size).await;
                setup_scenario(&mut runtime, scenario);
                if scenario == "grown_streaming_typing" {
                    simulate_turn_in_progress(&mut runtime);
                    runtime
                        .handle_server_event(ServerEvent::AssistantTextDelta {
                            text: "The cache contains ".into(),
                        })
                        .await
                        .unwrap();
                }
                for _ in 0..3 {
                    draw(&mut terminal, &mut runtime);
                    settle(&mut terminal, &mut runtime);
                    validate_frame(&runtime);
                }
                let mut metrics: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
                for sample in 0..samples {
                    prepare_rewind(&mut runtime, &mut terminal, scenario).await;
                    prepare_sample(&mut runtime, scenario);
                    let (event, expected) = prepare_event(&runtime, scenario, sample);
                    let start = Instant::now();
                    operate(&mut runtime, scenario, sample, event).await;
                    let handler_us = start.elapsed().as_micros() as u64;
                    let draw_start = Instant::now();
                    draw(&mut terminal, &mut runtime);
                    let draw_us = draw_start.elapsed().as_micros() as u64;
                    let total = start.elapsed().as_micros() as u64;
                    let t = runtime.last_frame_timing;
                    // A frame that painted the loading placeholder is counted,
                    // and the frames that finish the build are timed apart.
                    let settle_start = Instant::now();
                    let loading_frames = settle(&mut terminal, &mut runtime);
                    let settle_us = settle_start.elapsed().as_micros() as u64;
                    metrics
                        .entry("loading_frames")
                        .or_default()
                        .push(loading_frames);
                    metrics.entry("settle_us").or_default().push(settle_us);
                    validate_frame(&runtime);
                    validate_operation(&runtime, scenario, sample);
                    validate_mutation(&runtime, expected.as_ref());
                    let affected_rows = total_rows(&runtime);
                    let warm_start = Instant::now();
                    draw(&mut terminal, &mut runtime);
                    let warm_draw_us = warm_start.elapsed().as_micros() as u64;
                    validate_frame(&runtime);
                    assert_eq!(
                        total_rows(&runtime),
                        affected_rows,
                        "warm frame changed row count"
                    );
                    metrics
                        .entry("warm_draw_us")
                        .or_default()
                        .push(warm_draw_us);
                    for (name, value) in [
                        ("handler_draw_us", total),
                        ("handler_us", handler_us),
                        ("draw_us", draw_us),
                        ("search_us", t.search_us),
                        ("layout_predicates_us", t.layout_predicates_us),
                        ("state_build_us", t.state_build_us),
                        ("panels_render_us", t.panels_render_us),
                        ("ctx_us", t.ctx_us),
                        ("lua_us", t.lua_us),
                        ("node_us", t.node_us),
                        ("widget_us", t.widget_us),
                        ("state_us", t.state_us),
                        ("lookup_us", t.lookup_us),
                        ("store_us", t.store_us),
                    ] {
                        metrics.entry(name).or_default().push(value);
                    }
                }
                let metrics: BTreeMap<_, _> =
                    metrics.into_iter().map(|(k, v)| (k, summary(v))).collect();
                println!(
                    "RB_FRAME_BENCH {}",
                    serde_json::json!({
                        "schema_version": 1, "workload": workload, "message_count": messages.len(),
                        "fixture_sha256": fixture_sha256,
                        "scenario": scenario, "repetition": repetition, "sample_count": samples,
                        "width": width, "height": height, "rows": total_rows(&runtime),
                        "backend": "TestBackend", "renderer_error_probe": true, "warmup_draws": 3,
                        "diagnostics": 0, "render_failures": 0, "metrics": metrics,
                        "setup": {"kind":"incremental_events", "batch_size":batch_size,
                                  "runtime_reused_within_run":true,
                                  "persistent_state":"Lua VM, transcript/render caches, callback counter, streaming tail",
                                  "sample_setup":"bounded composer reset; live query reset to cach; rewind appends and warms two removable messages outside timer",
                                  "operation":scenario, "draw_kind":"first post-operation draw on grown caches; separate warm_draw_us redraw",
                                  "warm_redraw_each_sample":true,
                                  "stream_delta_bytes":if scenario == "grown_streaming_typing" {6} else {0}},
                    })
                );
            }
        }
    }
}

#[tokio::test]
#[ignore = "manual cold replay probe; failure outcomes are not valid latency samples"]
async fn ui_cold_replay_probe() {
    let repetitions = setting("RB_GROWTH_COST_REPETITIONS", 1);
    let width = u16::try_from(setting("RB_GROWTH_COST_WIDTH", 120)).unwrap();
    let height = u16::try_from(setting("RB_GROWTH_COST_HEIGHT", 40)).unwrap();
    let fixtures = workloads();
    let expected = fixtures.len() * repetitions;
    println!(
        "RB_COLD_PROBE_BEGIN {}",
        serde_json::json!({"records":expected})
    );
    let mut failed = 0;
    for (workload, messages) in fixtures {
        let fixture_sha256 = fixture_sha256(&messages);
        for repetition in 0..repetitions {
            let (_dir, mut runtime, _rx) = make_runtime().await;
            install_error_probe(&runtime);
            runtime.snapshot.transcript.messages = messages.clone();
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut draw_error = false;
            let start = Instant::now();
            let terminal_error = terminal
                .draw(|frame| {
                    draw_error = runtime.draw(frame).is_err();
                })
                .is_err();
            let elapsed_us = start.elapsed().as_micros() as u64;
            let protected_errors = runtime
                .lua
                .eval_json("return _rb_bench_renderer_failures")
                .unwrap()
                .as_u64()
                .unwrap();
            let diagnostics = runtime.diagnostics.all();
            let rows = runtime
                .surface
                .panel_state
                .get("transcript")
                .and_then(|v| v.get("total_rows"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let succeeded = !draw_error
                && !terminal_error
                && diagnostics.is_empty()
                && protected_errors == 0
                && rows > 0;
            failed += usize::from(!succeeded);
            println!(
                "RB_COLD_PROBE {}",
                serde_json::json!({
                    "schema_version":1, "workload":workload, "message_count":messages.len(),
                    "fixture_sha256":fixture_sha256,
                    "width":width, "height":height, "repetition":repetition,
                    "status":if succeeded {"rendered"} else {"failed"},
                    "elapsed_us":elapsed_us, "rows":rows, "draw_error":draw_error,
                    "terminal_error":terminal_error, "protected_errors":protected_errors,
                    "diagnostics":diagnostics.len(),
                    "budget_exceeded":diagnostics.iter().any(|d| d.message.contains("budget exceeded")),
                    "layout_predicates_us":runtime.last_frame_timing.layout_predicates_us,
                    "state_build_us":runtime.last_frame_timing.state_build_us,
                    "panels_render_us":runtime.last_frame_timing.panels_render_us,
                })
            );
        }
    }
    println!(
        "RB_COLD_PROBE_END {}",
        serde_json::json!({"records":expected,"failed":failed})
    );
    assert_eq!(
        failed, 0,
        "cold replay failures recorded; no fallback timing is a valid latency sample"
    );
}

#[tokio::test]
async fn growth_local_operations_smoke() {
    for &scenario in SCENARIOS {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        install_error_probe(&runtime);
        let messages = session(2);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
        grow(&mut runtime, &mut terminal, &messages, 2).await;
        setup_scenario(&mut runtime, scenario);
        draw(&mut terminal, &mut runtime);
        for sample in 0..1 {
            prepare_rewind(&mut runtime, &mut terminal, scenario).await;
            prepare_sample(&mut runtime, scenario);
            let (event, expected) = prepare_event(&runtime, scenario, sample);
            operate(&mut runtime, scenario, sample, event).await;
            draw(&mut terminal, &mut runtime);
            validate_frame(&runtime);
            validate_operation(&runtime, scenario, sample);
            validate_mutation(&runtime, expected.as_ref());
            if matches!(scenario, "grown_append" | "grown_rewind") {
                assert_eq!(
                    runtime.snapshot.transcript.messages.len(),
                    messages.len() + sample + 1
                );
                assert!(
                    runtime.snapshot.transcript.messages[..messages.len()] == messages,
                    "mutation changed original prefix"
                );
                // Compare the mutated cache with a fresh render, including the notice.
                let (_fresh_dir, mut fresh, _fresh_rx) = make_runtime().await;
                install_error_probe(&fresh);
                fresh.snapshot.transcript.messages = runtime.snapshot.transcript.messages.clone();
                let mut fresh_terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
                draw(&mut fresh_terminal, &mut fresh);
                validate_frame(&fresh);
                assert_eq!(
                    total_rows(&runtime),
                    total_rows(&fresh),
                    "mutated render cache is stale"
                );
            } else {
                assert!(
                    runtime.snapshot.transcript.messages == messages,
                    "local operation changed history: {scenario}"
                );
            }
        }
    }
}

#[tokio::test]
async fn growth_setup_keeps_every_message_and_a_working_viewport() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    install_error_probe(&runtime);
    let messages = session(2);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
    grow(&mut runtime, &mut terminal, &messages, 2).await;
    draw(&mut terminal, &mut runtime);
    validate_frame(&runtime);
    assert_eq!(runtime.snapshot.transcript.messages.len(), 6);
}

async fn complete_history(
    runtime: &mut TuiRuntime,
    terminal: &mut ratatui::Terminal<TestBackend>,
) -> Vec<u64> {
    let mut frames = Vec::new();
    let mut previous = (0, 0);
    // Result correlation, optional grouping, and row indexing each visit a
    // message at most once. Every loading frame must advance one of them.
    for _ in 0..runtime.snapshot.transcript.messages.len() * 3 + 2 {
        let start = Instant::now();
        draw(terminal, runtime);
        frames.push(start.elapsed().as_micros() as u64);
        assert!(
            runtime.diagnostics.all().is_empty(),
            "history render diagnostic"
        );
        assert_eq!(
            runtime
                .lua
                .eval_json("return _rb_bench_renderer_failures")
                .unwrap()
                .as_u64(),
            Some(0),
            "history renderer failed internally"
        );
        let panel = &runtime.surface.panel_state["transcript"];
        if panel["loading"].as_bool() != Some(true) {
            validate_frame(runtime);
            return frames;
        }
        let completed = (
            panel["correlation_progress"].as_u64().unwrap(),
            panel["loaded_messages"].as_u64().unwrap(),
        );
        assert!(
            completed > previous,
            "history build stopped making progress"
        );
        previous = completed;
        assert_eq!(panel["total_rows"].as_u64(), Some(0));
        assert!(runtime.transcript_item_map().is_empty());
        assert!(
            runtime.pump_ui_effects().await.unwrap().changed,
            "loading did not schedule another frame"
        );
    }
    panic!("history did not finish within its per-message phase budget");
}

#[tokio::test]
async fn cold_history_completes_through_redraw_effects() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    install_error_probe(&runtime);
    runtime.snapshot.transcript.messages = session(3);
    runtime.surface.mode = "insert".into();
    runtime
        .lua
        .eval_json(
            "rb.ui.history_slice_ms = nil; local t = 0; rb.ui.monotonic_ms = function() t = t + 25; return t end; return true",
        )
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
    draw(&mut terminal, &mut runtime);
    assert_eq!(runtime.surface.panel_state["transcript"]["loading"], true);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "x");
    let frames = complete_history(&mut runtime, &mut terminal).await;
    assert!(frames.len() > 1);
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
    let rows = total_rows(&runtime);
    draw(&mut terminal, &mut runtime);
    validate_frame(&runtime);
    assert_eq!(total_rows(&runtime), rows);
    assert!(!runtime.pump_ui_effects().await.unwrap().changed);
}

fn load_cost_config(runtime: &mut TuiRuntime, dir: &std::path::Path) {
    assert!(dir.is_dir(), "cost probe config directory does not exist");
    let sources = crate::lua::test_support::sources(dir);
    let loaded = build_lua_host(dir, &sources.bundled()).unwrap();
    assert!(
        loaded.problems.is_empty(),
        "cost probe config failed to load"
    );
    runtime.lua = loaded.host;
    runtime.ui_plugins = loaded.plugins;
    runtime.plugin_sources = sources;
    runtime.config_dir = dir.to_path_buf();
    runtime.surface.mode = "insert".into();
}

#[tokio::test]
async fn history_cost_probe_loads_explicit_config() {
    let (dir, mut runtime, _rx) = make_runtime().await;
    std::fs::write(dir.path().join("init.lua"), "_G._cost_config_loaded = true").unwrap();
    load_cost_config(&mut runtime, dir.path());
    assert_eq!(
        runtime.lua.eval_json("return _cost_config_loaded").unwrap(),
        true
    );
    install_error_probe(&runtime);
    runtime.snapshot.transcript.messages = session(2);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
    complete_history(&mut runtime, &mut terminal).await;
    validate_frame(&runtime);
}

#[tokio::test]
#[ignore = "manual full cold-history completion probe; validates every cooperative frame"]
async fn ui_cold_history_completion_cost() {
    // Only this explicitly requested manual probe loads caller-trusted Lua.
    let config_dir = std::env::var_os("RB_GROWTH_COST_CONFIG_DIR").map(std::path::PathBuf::from);
    let width = u16::try_from(setting("RB_GROWTH_COST_WIDTH", 120)).unwrap();
    let height = u16::try_from(setting("RB_GROWTH_COST_HEIGHT", 40)).unwrap();
    let repetitions = setting("RB_GROWTH_COST_REPETITIONS", 1);
    for (workload, messages) in workloads() {
        let fixture = fixture_sha256(&messages);
        for repetition in 0..repetitions {
            let (_dir, mut runtime, _rx) = make_runtime().await;
            if let Some(dir) = &config_dir {
                load_cost_config(&mut runtime, dir);
            }
            install_error_probe(&runtime);
            runtime.snapshot.transcript.messages = messages.clone();
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            let start = Instant::now();
            let frames = complete_history(&mut runtime, &mut terminal).await;
            let complete_us = start.elapsed().as_micros() as u64;
            let warm_start = Instant::now();
            draw(&mut terminal, &mut runtime);
            let warm_us = warm_start.elapsed().as_micros() as u64;
            validate_frame(&runtime);
            assert!(!runtime.pump_ui_effects().await.unwrap().changed);
            println!(
                "RB_COLD_COMPLETE {}",
                serde_json::json!({
                    "schema_version": 1, "workload":workload, "fixture_sha256":fixture,
                    "message_count":messages.len(), "width":width, "height":height,
                    "repetition":repetition, "backend":"TestBackend", "pacing":"none",
                    "frames":frames.len(), "first_frame_us":frames[0],
                    "max_frame_us":frames.iter().max().unwrap(), "complete_us":complete_us,
                    "configured_ui":config_dir.is_some(),
                    "warm_draw_us":warm_us, "frame_samples_us":frames,
                    "rows":total_rows(&runtime), "diagnostics":0, "render_failures":0,
                })
            );
        }
    }
}

fn sidebar_resize_layout(runtime: &mut TuiRuntime) {
    runtime.surface.mode = "insert".into();
    runtime.surface.hidden_panels.clear();
    runtime
        .lua
        .eval_json(
            r#"
        rb.ui.panel.register("resize_sidebar", {
            group = "sidebar", render = function() return "SIDEBAR_PROBE" end,
        })
        rb.ui.keymap.set("insert", "<C-b>", "toggle_panel.sidebar")
        rb.ui.layout.replace("default", { root = { direction = "horizontal", children = {
            { panel = "transcript", grow = 1 },
            { panel = "resize_sidebar", width = 36 },
        } } })
        return true
    "#,
        )
        .unwrap();
}

async fn toggle_sidebar_visible(
    runtime: &mut TuiRuntime,
    terminal: &mut ratatui::Terminal<TestBackend>,
    width: u16,
    height: u16,
) -> Vec<u64> {
    let hidden_before = runtime.surface.hidden_panels.contains("resize_sidebar");
    let mut started = Instant::now();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    let hidden = runtime.surface.hidden_panels.contains("resize_sidebar");
    assert_ne!(hidden, hidden_before, "Ctrl-B did not toggle the sidebar");
    let transcript_width = if hidden { width } else { width - 36 };
    let mut frames = Vec::new();
    for _ in 0..runtime.snapshot.transcript.messages.len() + 2 {
        draw(terminal, runtime);
        frames.push(started.elapsed().as_micros() as u64);
        assert!(
            runtime.diagnostics.all().is_empty(),
            "sidebar resize render diagnostic"
        );
        assert_eq!(
            runtime
                .lua
                .eval_json("return _rb_bench_renderer_failures")
                .unwrap()
                .as_u64(),
            Some(0)
        );
        let buffer = terminal.backend().buffer();
        let transcript_text = (0..height)
            .map(|y| {
                (0..transcript_width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !transcript_text.contains("Loading conversation"),
            "sidebar toggle replaced the transcript with a loading notice"
        );
        assert!(
            !transcript_text.trim().is_empty(),
            "sidebar toggle blanked the transcript"
        );
        let sidebar_visible = buffer
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
            .contains("SIDEBAR_PROBE");
        assert_eq!(
            sidebar_visible, !hidden,
            "sidebar visibility did not change on screen"
        );
        if runtime.surface.panel_state["transcript"]["loading"] != true {
            validate_frame(runtime);
            assert!(!runtime.pump_ui_effects().await.unwrap().changed);
            return frames;
        }
        assert!(runtime.pump_ui_effects().await.unwrap().changed);
        started = Instant::now();
    }
    panic!("sidebar resize did not complete");
}

#[tokio::test]
async fn sidebar_toggle_keeps_transcript_visible_and_reuses_both_widths() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    install_error_probe(&runtime);
    sidebar_resize_layout(&mut runtime);
    runtime.snapshot.transcript.messages = session(4);
    runtime
        .lua
        .eval_json("rb.ui.history_slice_ms = nil; local t=0; rb.ui.monotonic_ms=function() t=t+25; return t end; return true")
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(99, 40)).unwrap();
    complete_history(&mut runtime, &mut terminal).await;
    assert!(
        toggle_sidebar_visible(&mut runtime, &mut terminal, 99, 40)
            .await
            .len()
            > 1
    );
    for _ in 0..4 {
        assert_eq!(
            toggle_sidebar_visible(&mut runtime, &mut terminal, 99, 40)
                .await
                .len(),
            1,
            "a completed sidebar width must not rebuild history"
        );
    }
}

#[tokio::test]
#[ignore = "manual real Ctrl-B resize probe; validates visible transcript on every frame"]
async fn ui_sidebar_resize_cost() {
    let width = u16::try_from(setting("RB_GROWTH_COST_WIDTH", 99)).unwrap();
    let height = u16::try_from(setting("RB_GROWTH_COST_HEIGHT", 70)).unwrap();
    assert!(width >= 80 && height >= 20);
    let repetitions = setting("RB_GROWTH_COST_REPETITIONS", 1);
    for (workload, messages) in workloads() {
        let fixture = fixture_sha256(&messages);
        for repetition in 0..repetitions {
            let (_dir, mut runtime, _rx) = make_runtime().await;
            install_error_probe(&runtime);
            sidebar_resize_layout(&mut runtime);
            runtime.snapshot.transcript.messages = messages.clone();
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            complete_history(&mut runtime, &mut terminal).await;
            for toggle in 0..6 {
                let frames =
                    toggle_sidebar_visible(&mut runtime, &mut terminal, width, height).await;
                if toggle > 0 {
                    assert_eq!(frames.len(), 1, "completed width was rebuilt");
                }
                println!(
                    "RB_SIDEBAR_RESIZE {}",
                    serde_json::json!({
                        "schema_version":1,"workload":workload,"fixture_sha256":fixture,
                        "message_count":messages.len(),"width":width,"height":height,
                        "repetition":repetition,"toggle":toggle,"backend":"TestBackend","pacing":"none",
                        "sidebar_visible":!runtime.surface.hidden_panels.contains("resize_sidebar"),
                        "frames":frames.len(),"first_frame_us":frames[0],
                        "max_frame_us":frames.iter().max().unwrap(),"frame_samples_us":frames,
                        "rows":total_rows(&runtime),"diagnostics":0,"render_failures":0,
                    })
                );
            }
        }
    }
}
