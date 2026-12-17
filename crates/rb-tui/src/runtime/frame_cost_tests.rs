//! Frame cost on a long session: about 5,000 transcript rows of Markdown
//! prose, code blocks, tables and diff cards, driven through the same key and
//! server-event paths the loop uses.

use super::tests::make_runtime;
use super::*;
use ratatui::backend::TestBackend;
use rb_ipc::{ContentBlock, Role, TranscriptMessage};

fn reply(n: usize) -> String {
    format!(
        "## Step {n}: the cache layer\n\n\
         The **fast path** reads from `Cache::get` and falls back to the \
         store. See [the design note](https://example.com/design/{n}) for \
         *why* it is ordered this way.\n\n\
         - first point about `module_{n}`\n\
         - second point with a nested list\n  \
         - inner item one\n  \
         - inner item two\n\n\
         ```rust\n\
         fn lookup(key: &str) -> Option<Value> {{\n    \
         let hit = HOT.get(key)?;\n    \
         Some(hit.clone())\n\
         }}\n\
         ```\n\n\
         | name | calls | p99 |\n|------|------:|----:|\n\
         | get  | 1200  | 3ms |\n| put  | 310   | 9ms |\n"
    )
}

fn edit_call(n: usize) -> ContentBlock {
    ContentBlock::ToolUse {
        id: format!("tool-{n}"),
        name: "edit_file".into(),
        input: serde_json::json!({
            "path": format!("src/module_{n}.rs"),
            "old": "fn old() {}",
            "new": "fn new() { do_thing(); }",
        }),
        preview: Some(format!(
            "--- src/module_{n}.rs\n+++ src/module_{n}.rs\n\
             @@ -1,4 +1,4 @@\n fn keep() {{}}\n-fn old() {{}}\n+fn new() {{ do_thing(); }}\n fn tail() {{}}"
        )),
    }
}

fn edit_result(n: usize) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: format!("tool-{n}"),
            output: format!("edited src/module_{n}.rs (1 hunk, +1 -1)"),
            is_error: false,
            tool_name: Some("edit_file".into()),
            input: Some(serde_json::json!({ "path": format!("src/module_{n}.rs") })),
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        }],
    )
}

/// One turn: a prompt, a Markdown reply that ends in an edit, and its result.
fn turn(n: usize) -> [TranscriptMessage; 3] {
    [
        TranscriptMessage::user_text(format!("Explain step {n} of the cache design.")),
        TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: reply(n) }, edit_call(n)],
        ),
        edit_result(n),
    ]
}

pub(super) fn session(turns: usize) -> Vec<TranscriptMessage> {
    (0..turns).flat_map(turn).collect()
}

// Nearest-rank percentiles; integer microseconds match FrameDrawTiming.
pub(super) fn summary(mut values: Vec<u64>) -> serde_json::Value {
    assert!(!values.is_empty());
    values.sort_unstable();
    let percentile = |p: usize| values[(values.len() * p).div_ceil(100) - 1];
    serde_json::json!({
        "p50": percentile(50), "p95": percentile(95), "p99": percentile(99),
        "max": values.last().unwrap(),
        "mean": values.iter().map(|&v| v as f64).sum::<f64>() / values.len() as f64,
    })
}

pub(super) fn counts(value: &str) -> Result<Vec<usize>, &'static str> {
    value
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<usize>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or("expected comma-separated positive integers")
        })
        .collect()
}

pub(super) fn setting(name: &str, default: usize) -> usize {
    match std::env::var(name) {
        Ok(value) => {
            let parsed = counts(&value).expect("invalid benchmark setting");
            assert_eq!(parsed.len(), 1, "{name} expects one integer");
            parsed[0]
        }
        Err(std::env::VarError::NotPresent) => default,
        Err(_) => panic!("invalid benchmark setting encoding"),
    }
}

// Reconstruct transcript data, including rewinds/replacements, without loading
// the session's plugins, metadata or daemon state. Malformed input fails closed.
#[derive(serde::Deserialize)]
#[serde(tag = "t")]
enum LogRecord {
    #[serde(rename = "header")]
    Header { v: u32 },
    #[serde(rename = "msg")]
    Message { m: TranscriptMessage },
    #[serde(rename = "reset")]
    Reset { messages: Vec<TranscriptMessage> },
    #[serde(other)]
    Other,
}

pub(super) fn load_records(
    reader: impl std::io::BufRead,
) -> Result<Vec<TranscriptMessage>, String> {
    let mut messages = Vec::new();
    let mut header_seen = false;
    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|_| format!("read failure at line {}", index + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        // Never include serde's error or the record: either can contain content.
        let record = serde_json::from_str::<LogRecord>(&line)
            .map_err(|_| format!("invalid record at line {}", index + 1))?;
        match record {
            LogRecord::Header { v } => {
                if header_seen || v > rb_schema::SESSION_FORMAT_VERSION {
                    return Err(format!(
                        "duplicate or unsupported header at line {}",
                        index + 1
                    ));
                }
                header_seen = true;
            }
            _ if !header_seen => return Err("log must start with a header".into()),
            LogRecord::Message { m } => messages.push(m),
            LogRecord::Reset {
                messages: replacement,
            } => messages = replacement,
            LogRecord::Other => {}
        }
    }
    if !header_seen {
        return Err("log has no header".into());
    }
    Ok(messages)
}

pub(super) fn draw(terminal: &mut ratatui::Terminal<TestBackend>, runtime: &mut TuiRuntime) {
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");
}

/// Draw until the transcript has finished building and return how many extra
/// frames that took. History work is sliced (c73e5ce7), so a long transcript
/// legitimately paints a loading placeholder for some frames.
pub(super) fn settle(
    terminal: &mut ratatui::Terminal<TestBackend>,
    runtime: &mut TuiRuntime,
) -> u64 {
    let loading = |runtime: &TuiRuntime| {
        runtime
            .surface
            .panel_state
            .get("transcript")
            .and_then(|p| p.get("loading"))
            == Some(&serde_json::Value::Bool(true))
    };
    let mut frames = 0;
    while loading(runtime) {
        assert!(frames < 10_000, "transcript never finished building");
        draw(terminal, runtime);
        frames += 1;
    }
    frames
}

pub(super) fn total_rows(runtime: &TuiRuntime) -> u64 {
    runtime
        .surface
        .panel_state
        .get("transcript")
        .and_then(|p| p.get("total_rows"))
        .and_then(|v| v.as_u64())
        .expect("transcript panel state has no row count")
}

// Count protected-call errors too: content renderers and tool-card renderers
// can swallow them internally and paint a deceptively fast generic fallback.
pub(super) fn install_error_probe(runtime: &TuiRuntime) {
    runtime
        .lua
        .eval_json(
            r#"
        _rb_bench_renderer_failures = 0
        local protected_call = pcall
        pcall = function(...)
            local results = table.pack(protected_call(...))
            if not results[1] then
                _rb_bench_renderer_failures = _rb_bench_renderer_failures + 1
            end
            return table.unpack(results, 1, results.n)
        end
        return true
    "#,
        )
        .expect("install benchmark renderer probe");
}

pub(super) fn validate_frame(runtime: &TuiRuntime) {
    if !runtime.diagnostics.all().is_empty() {
        // Renderer error messages can contain transcript text; report only
        // classification and timing, even when a benchmark fails.
        let kinds: Vec<_> = runtime.diagnostics.all().iter().map(|d| &d.kind).collect();
        let budget_exceeded = runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("budget exceeded"));
        panic!(
            "benchmark encountered UI diagnostics: {kinds:?}, budget_exceeded={budget_exceeded}, timing={:?}",
            runtime.last_frame_timing
        );
    }
    assert_eq!(
        runtime
            .lua
            .eval_json("return _rb_bench_renderer_failures")
            .unwrap(),
        serde_json::json!(0),
        "benchmark encountered a nested renderer failure"
    );
    assert!(total_rows(runtime) > 0, "transcript was not rendered");
}

// Run: bbcargo test --release -p rb-tui --lib long_session_frame_cost -- --ignored --nocapture
// RB_FRAME_COST_TURNS=10,150,1500 (single integers still supported, 3 messages/turn).
// RB_FRAME_COST_LOG selects a read-only JSONL replay instead; RB_FRAME_COST_LIMITS
// selects message prefixes (default full log; counts beyond EOF are rejected).
// RB_FRAME_COST_SAMPLES=10, RB_FRAME_COST_REPETITIONS=1, WIDTH=120, HEIGHT=40
// (all with RB_FRAME_COST_ prefix). SPLITS is obsolete: stages always emitted.
// Each sample gets a fresh runtime/backend; warm scenarios get three setup draws.
// Setup, cloning and event construction are outside timing. Repetitions produce
// separate reports, not averages of averages. Cold means renderer-cold, not OS-cold.
// Mock client + TestBackend excludes terminal output, scheduling/input queue delay,
// daemon/network latency and real token cadence. Stage timings overlap: do not sum.
#[tokio::test]
#[ignore = "manual profiling harness; prints content-free JSON timings"]
async fn long_session_frame_cost() {
    let samples = setting("RB_FRAME_COST_SAMPLES", 10);
    let repetitions = setting("RB_FRAME_COST_REPETITIONS", 1);
    let width = u16::try_from(setting("RB_FRAME_COST_WIDTH", 120)).expect("width exceeds u16");
    let height = u16::try_from(setting("RB_FRAME_COST_HEIGHT", 40)).expect("height exceeds u16");
    let workloads = if let Some(path) = std::env::var_os("RB_FRAME_COST_LOG") {
        let file =
            std::fs::File::open(path).unwrap_or_else(|_| panic!("cannot open benchmark log"));
        let messages = load_records(std::io::BufReader::new(file)).unwrap();
        assert!(!messages.is_empty(), "log contains no messages");
        let limits = std::env::var("RB_FRAME_COST_LIMITS")
            .map(|v| counts(&v).expect("invalid limits"))
            .unwrap_or_else(|_| vec![messages.len()]);
        limits
            .into_iter()
            .map(|limit| {
                assert!(limit <= messages.len(), "prefix exceeds message count");
                ("log_prefix", messages[..limit].to_vec())
            })
            .collect::<Vec<_>>()
    } else {
        assert!(
            std::env::var_os("RB_FRAME_COST_LIMITS").is_none(),
            "limits require log"
        );
        counts(&std::env::var("RB_FRAME_COST_TURNS").unwrap_or_else(|_| "10,150,1500".into()))
            .expect("invalid turns")
            .into_iter()
            .map(|n| ("synthetic", session(n)))
            .collect()
    };
    for (workload, messages) in workloads {
        for repetition in 0..repetitions {
            for scenario in [
                "cold_paint",
                "warmed_idle",
                "typing",
                "scroll_offset_and_paint",
                "streaming_delta_and_paint",
                "streaming_delta_key_and_paint",
                "message_appended",
                "typing_with_active_search",
            ] {
                let mut metrics: std::collections::BTreeMap<&str, Vec<u64>> = Default::default();
                let mut rows = 0;
                let mut diagnostics = 0;
                let mut render_failures = 0;
                for _ in 0..samples {
                    let (_dir, mut runtime, _rx) = make_runtime().await;
                    install_error_probe(&runtime);
                    runtime.snapshot.transcript.messages = messages.clone();
                    runtime.surface.mode = "insert".into();
                    runtime.surface.input.text = "bounded input".into();
                    runtime.surface.input.cursor = runtime.surface.input.text.len();
                    if scenario == "typing_with_active_search" {
                        runtime.surface.search_query = Some("cache".into());
                    }
                    if scenario.starts_with("streaming_") {
                        super::tests::simulate_turn_in_progress(&mut runtime);
                        runtime
                            .handle_server_event(ServerEvent::AssistantTextDelta {
                                text: "The **cache** contains ".into(),
                            })
                            .await
                            .expect("stream setup failed");
                    }
                    let mut terminal =
                        ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                    if scenario != "cold_paint" {
                        for _ in 0..3 {
                            draw(&mut terminal, &mut runtime);
                            validate_frame(&runtime);
                        }
                    }
                    let event = if scenario.starts_with("streaming_") {
                        Some(ServerEvent::AssistantTextDelta {
                            text: "one entry. ".into(),
                        })
                    } else if scenario == "message_appended" {
                        Some(ServerEvent::MessageAdded {
                            message: TranscriptMessage::new(
                                Role::Assistant,
                                vec![ContentBlock::Text {
                                    text: reply(messages.len()),
                                }],
                            ),
                        })
                    } else {
                        None
                    };
                    let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
                    let started = Instant::now();
                    if let Some(event) = event {
                        assert!(
                            runtime.handle_server_event(event).await.is_ok(),
                            "event failed"
                        );
                    }
                    if matches!(
                        scenario,
                        "typing" | "streaming_delta_key_and_paint" | "typing_with_active_search"
                    ) {
                        assert!(runtime.handle_key(key).await.is_ok(), "key failed");
                    }
                    if scenario == "scroll_offset_and_paint" {
                        runtime
                            .surface
                            .scroll_offsets
                            .insert("transcript".into(), 3);
                    }
                    let handler_us = started.elapsed().as_micros() as u64;
                    let draw_start = Instant::now();
                    draw(&mut terminal, &mut runtime);
                    let draw_us = draw_start.elapsed().as_micros() as u64;
                    let total = started.elapsed().as_micros() as u64;
                    let t = runtime.last_frame_timing;
                    validate_frame(&runtime);
                    for (name, value) in [
                        ("handler_draw_us", total),
                        ("handler_us", handler_us),
                        ("draw_us", draw_us),
                        ("search_us", t.search_us),
                        ("layout_predicates_us", t.layout_predicates_us),
                        ("state_build_us", t.state_build_us),
                        ("ctx_us", t.ctx_us),
                        ("lua_us", t.lua_us),
                        ("node_us", t.node_us),
                        ("widget_us", t.widget_us),
                        ("state_us", t.state_us),
                        ("lookup_us", t.lookup_us),
                        ("store_us", t.store_us),
                        ("panels_render_us", t.panels_render_us),
                    ] {
                        metrics.entry(name).or_default().push(value);
                    }
                    rows = total_rows(&runtime);
                    diagnostics += runtime.diagnostics.all().len();
                    render_failures += runtime
                        .diagnostics
                        .all()
                        .iter()
                        .filter(|d| {
                            matches!(
                                d.kind,
                                UiDiagnosticKind::RendererError | UiDiagnosticKind::RendererTimeout
                            )
                        })
                        .count();
                }
                let metrics: std::collections::BTreeMap<_, _> = metrics
                    .into_iter()
                    .map(|(name, values)| (name, summary(values)))
                    .collect();
                println!(
                    "RB_FRAME_BENCH {}",
                    serde_json::json!({
                        "schema_version": 1, "workload": workload, "message_count": messages.len(),
                        "rows": rows, "width": width, "height": height, "scenario": scenario,
                        "sample_count": samples, "repetition": repetition, "metrics": metrics,
                        "diagnostics": diagnostics, "render_failures": render_failures,
                        "backend": "TestBackend", "renderer_error_probe": true,
                        "warmup_draws": if scenario == "cold_paint" {0} else {3},
                    })
                );
                assert_eq!(render_failures, 0, "benchmark measured renderer fallback");
                assert_eq!(diagnostics, 0, "benchmark encountered diagnostics");
                assert!(rows > 0, "transcript was not rendered");
            }
        }
    }
}

// Kept in this module to share fixtures without changing the legacy workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoverageCase {
    PredicateOne,
    PredicateSeveral,
    Sidebars,
    Palette,
    Picker,
    PickerNodes,
    KitPick,
    Approval,
    Plugin,
    Resize,
    Jobs,
    Teams,
    Turns,
    Files,
    Mcp,
    Theme,
    KitWin,
    KitDialog,
    KitPrompt,
}

impl CoverageCase {
    const ALL: [Self; 19] = [
        Self::PredicateOne,
        Self::PredicateSeveral,
        Self::Sidebars,
        Self::Palette,
        Self::Picker,
        Self::PickerNodes,
        Self::KitPick,
        Self::Approval,
        Self::Plugin,
        Self::Resize,
        Self::Jobs,
        Self::Teams,
        Self::Turns,
        Self::Files,
        Self::Mcp,
        Self::Theme,
        Self::KitWin,
        Self::KitDialog,
        Self::KitPrompt,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::PredicateOne => "coverage_predicate_one",
            Self::PredicateSeveral => "coverage_predicate_several",
            Self::Sidebars => "coverage_populated_sidebars",
            Self::Palette => "coverage_command_palette",
            Self::Picker => "coverage_lua_picker",
            Self::PickerNodes => "coverage_picker_nodes",
            Self::KitPick => "coverage_kit_pick",
            Self::Approval => "coverage_approval_diff",
            Self::Plugin => "coverage_custom_plugin",
            Self::Resize => "coverage_resize",
            Self::Jobs => "coverage_jobs",
            Self::Teams => "coverage_teams",
            Self::Turns => "coverage_turn_picker",
            Self::Files => "coverage_file_picker",
            Self::Mcp => "coverage_mcp",
            Self::Theme => "coverage_theme_change",
            Self::KitWin => "coverage_kit_win",
            Self::KitDialog => "coverage_kit_dialog",
            Self::KitPrompt => "coverage_kit_prompt",
        }
    }

    fn predicates(self) -> usize {
        match self {
            Self::PredicateOne => 1,
            Self::PredicateSeveral => 4,
            _ => 0,
        }
    }
}

fn coverage_cases(value: &str) -> Result<Vec<CoverageCase>, &'static str> {
    let mut result = Vec::new();
    for name in value.split(',').map(str::trim) {
        let case = CoverageCase::ALL
            .into_iter()
            .find(|c| c.name() == name)
            .ok_or("unknown coverage scenario")?;
        if result.contains(&case) {
            return Err("duplicate coverage scenario");
        }
        result.push(case);
    }
    Ok(result)
}

fn coverage_lua(runtime: &TuiRuntime, code: &str) {
    // Do not print Lua errors: a replay might eventually supply private content.
    assert!(
        runtime
            .lua
            .eval_json(&format!("{code}\nreturn true"))
            .is_ok(),
        "coverage setup failed"
    );
}

async fn coverage_setup(runtime: &mut TuiRuntime, case: CoverageCase, items: usize) {
    assert!(
        items >= 2,
        "coverage items must be at least two for selection and mixed statuses"
    );
    coverage_lua(runtime, &format!("coverage_item_count = {items}"));
    coverage_lua(runtime, "coverage_files_built = 0");
    let predicates = case.predicates();
    if predicates > 0 {
        coverage_lua(
            runtime,
            &format!(
                r#"
            coverage_predicates = 0
            local children = {{ {{ panel = "transcript", grow = 1 }} }}
            for i = 1, {predicates} do
                local id = "coverage_gate_" .. i
                rb.ui.panel.register(id, {{ render = function() return "GATE_VISIBLE" end }})
                children[#children + 1] = {{ panel = id, height = 1, when = function(state)
                    assert(type(state.transcript.messages) == "table")
                    coverage_predicates = coverage_predicates + 1
                    return #state.transcript.messages > 0
                end }}
            end
            rb.ui.layout.replace("default", {{ root = {{ direction = "vertical", children = children }} }})
        "#
            ),
        );
    }
    match case {
        CoverageCase::Sidebars => {
            let todos: Vec<_> = (0..items)
                .map(|i| {
                    serde_json::json!({
                        "content": format!("TODO_VISIBLE_{i}"), "status": "pending"
                    })
                })
                .collect();
            runtime.snapshot.plugins.insert(
                "todo".into(),
                BTreeMap::from([("items".into(), serde_json::json!(todos))]),
            );
            runtime.snapshot.runs.active_count = items;
            for i in 0..items {
                runtime.snapshot.runs.by_id.insert(
                    format!("run-{i}"),
                    serde_json::json!({
                        "agent_id": "AGENT_VISIBLE", "status": "running"
                    }),
                );
            }
            coverage_lua(
                runtime,
                r#"
                rb.ui.layout.replace("default", { root = { direction = "horizontal", children = {
                    { panel = "transcript", grow = 1 },
                    { direction = "vertical", width = 38, children = {
                        { panel = "todo", grow = 1 }, { panel = "agents", grow = 1 }
                    } }
                } } })
            "#,
            );
        }
        CoverageCase::Palette => {
            runtime
                .dispatch_action(UiAction::CommandPalette)
                .await
                .unwrap();
            runtime.pump_ui_effects().await.unwrap();
            assert_eq!(runtime.lua_ui.windows.wins.len(), 1);
        }
        CoverageCase::Picker => coverage_lua(
            runtime,
            r#"
            rb.ui.picker.open({ title = "COVERAGE_PICKER", items = function()
                coverage_items = (coverage_items or 0) + 1
                local items = {}
                for i = 1, coverage_item_count do items[i] = { label = "PICKER_ITEM_" .. i } end
                return items
            end, on_select = function(item) coverage_choice = item.label end })
        "#,
        ),
        // The same picker with no box of its own: a window paints its query
        // line and list through the picker render nodes, sized to the window.
        CoverageCase::PickerNodes => coverage_lua(
            runtime,
            r#"
            coverage_nodes_renders = 0
            local pid = rb.ui.picker.open({ title = "COVERAGE_NODES", render = "nodes",
                items = function()
                    local items = {}
                    for i = 1, coverage_item_count do items[i] = { label = "NODES_ITEM_" .. i } end
                    return items
                end, on_select = function() end })
            rb.ui.win.open({ title = "PICKER_NODES_VISIBLE", width = "50%", height = "60%",
                render = function()
                    coverage_nodes_renders = coverage_nodes_renders + 1
                    return { kind = "vstack", children = {
                        { kind = "picker_query", picker = pid },
                        { kind = "picker_list", picker = pid },
                    } }
                end })
        "#,
        ),
        // The same picker again, as `rb.ui.kit.pick` mounts it: a kit window
        // of a preset whose picker render nodes paint it. Typing must cost
        // what the bare window of `PickerNodes` costs: the query and the
        // selection are native, and the window's cached render is reused.
        CoverageCase::KitPick => coverage_lua(
            runtime,
            r#"
            coverage_kit_pick_items = 0
            rb.ui.kit.pick.open({ title = "COVERAGE_KIT_PICK",
                items = function()
                    coverage_kit_pick_items = coverage_kit_pick_items + 1
                    local items = {}
                    for i = 1, coverage_item_count do items[i] = { label = "KIT_PICK_ITEM_" .. i } end
                    return items
                end,
                on_select = function() end })
        "#,
        ),
        // One focused dialog over the transcript that reads the snapshot,
        // mounted through `rb.ui.kit.Win`.
        CoverageCase::KitDialog => coverage_lua(
            runtime,
            r#"
            rb.ui.kit.Win.new({ style = "dialog", title = "COVERAGE_KIT_DIALOG",
                render = function(_, ctx)
                    assert(#ctx.state.transcript.messages > 0)
                    coverage_kit_dialog = (coverage_kit_dialog or 0) + 1
                    return "KIT_DIALOG_VISIBLE"
                end }):mount()
            -- Mounting reads rb.opt.ui.kit through pcalls that fail past the
            -- end of a list on purpose; the probe watches the frames only.
            _rb_bench_renderer_failures = 0
        "#,
        ),
        // A prompt: a dialog holding an `input` node. The update types a
        // character, which the host edits and paints with no render.
        CoverageCase::KitPrompt => coverage_lua(
            runtime,
            r#"
            coverage_kit_prompt, coverage_kit_changes = 0, 0
            rb.ui.kit.Win.new({ style = "dialog", title = "COVERAGE_KIT_PROMPT",
                render = function(_, ctx)
                    coverage_kit_prompt = coverage_kit_prompt + 1
                    return { kind = "input", id = "q", prompt = "> ", default = "KIT_PROMPT_VALUE" }
                end }):mount()
            local win = rb.ui.win.list()[1]
            rb.ui.win.update(win.id, { on_input = function() coverage_kit_changes = coverage_kit_changes + 1 end })
            _rb_bench_renderer_failures = 0
        "#,
        ),
        CoverageCase::Approval => {
            runtime
                .snapshot
                .transcript
                .messages
                .push(TranscriptMessage::new(
                    Role::Assistant,
                    vec![edit_call(9999)],
                ));
            runtime.snapshot.approval.batch.push(crate::state::ApprovalRequestView {
                approval_id: "coverage-approval".into(), session_id: "s-1".into(),
                tool_name: "edit_file".into(),
                args: serde_json::json!({"path":"src/module_9999.rs", "old_string":"fn old() {}", "new_string":"fn new() { do_thing(); }"}),
                has_preview: true, ..Default::default()
            });
            runtime.surface.mode = "approval".into();
        }
        CoverageCase::Plugin => coverage_lua(
            runtime,
            r#"
            coverage_panel, coverage_segment, coverage_content = 0, 0, 0
            rb.ui.panel.register("coverage_plugin", { render = function(ctx)
                assert(#ctx.state.transcript.messages > 0)
                coverage_panel = coverage_panel + 1
                return "PLUGIN_PANEL"
            end })
            rb.ui.statusline.segment("coverage_segment", { render = function()
                coverage_segment = coverage_segment + 1
                return "PLUGIN_STATUS"
            end })
            rb.ui.statusline.patch("default", { left = { "coverage_segment" }, center = {}, right = {} })
            rb.ui.renderer.replace("content.text", { render = function(block)
                coverage_content = coverage_content + 1
                return { kind = "text", text = "PLUGIN_CONTENT " .. tostring(#block.text) }
            end })
            rb.ui.layout.replace("default", { root = { direction = "vertical", children = {
                { panel = "transcript", grow = 1 }, { panel = "coverage_plugin", height = 2 },
                { panel = "statusline", height = 1 }, { panel = "input", height = 7 }
            } } })
            rb.ui.input.set("PLUGIN_EFFECT")
        "#,
        ),
        CoverageCase::Jobs => {
            runtime.snapshot.jobs.replace(
                (0..items)
                    .map(|i| rb_schema::job::JobInfo {
                        id: format!("JOB_VISIBLE_{i}"),
                        command: format!("echo JOB_COMMAND_{i}"),
                        status: if i == 0 {
                            rb_schema::job::JobStatus::Running
                        } else {
                            rb_schema::job::JobStatus::Exited
                        },
                        exit_code: (i > 0).then_some(0),
                        signal: None,
                        started_at: 1,
                        finished_at: (i > 0).then_some(2),
                        log_path: format!("/synthetic/job_{i}.log"),
                        log_bytes: 128,
                        cwd: None,
                    })
                    .collect(),
            );
            runtime
                .execute_command("/jobs", "s-1".to_string())
                .await
                .unwrap();
        }
        CoverageCase::Teams => {
            runtime.snapshot.teams.by_id.insert(
                "coverage".into(),
                serde_json::json!({"name":"TEAM_VISIBLE"}),
            );
            runtime.snapshot.teams.messages = (0..items).map(|i| serde_json::json!({
                "team_id":"coverage", "from_agent":"worker", "text":format!("TEAM_MESSAGE_{i}"), "direction":"inbound"
            })).collect();
            coverage_lua(
                runtime,
                r#"
                rb.ui.layout.replace("default", { root = { direction = "horizontal", children = {
                    { panel = "transcript", grow = 1 },
                    { direction = "vertical", width = 38, children = {
                        { panel = "team_messages", grow = 1, min_height = 6 },
                        { panel = "run_progress", height = 7 },
                        { panel = "pipeline_progress", height = 7 },
                        { panel = "shared_context", height = 6 },
                    } }
                } } })
            "#,
            );
        }
        CoverageCase::Turns => {
            runtime
                .execute_command("/rewind", "s-1".to_string())
                .await
                .unwrap();
            let turns = (0..items)
                .map(|i| rb_ipc::TurnInfo {
                    message_id: format!("turn-{i}"),
                    index: i + 1,
                    created_at: 1,
                    preview: format!("TURN_VISIBLE_{i}"),
                    prompt: format!("TURN_VISIBLE_{i}"),
                    images: vec![],
                    removed_messages: 2,
                    files_changed: 0,
                    snapshot_paths: None,
                })
                .collect();
            runtime
                .handle_server_event(ServerEvent::TurnList {
                    session_id: "s-1".into(),
                    revision: 7,
                    turns,
                    branches: Vec::new(),
                    snapshot_refusal: None,
                })
                .await
                .unwrap();
        }
        // A long fixed list — a walk of a tree, once — in a kit window, whose filtering stays native. The
        // build counter proves a keystroke runs no Lua proportional to the
        // tree, however large `coverage_item_count` (and the tree) is.
        CoverageCase::Files => coverage_lua(
            runtime,
            r#"
            coverage_files_built = coverage_files_built + 1
            local items = {}
            for i = 1, coverage_item_count do
                items[i] = { label = "src/FILE_VISIBLE_" .. i .. ".rs" }
            end
            rb.ui.kit.pick.open({ title = "COVERAGE_FILES", items = items,
                on_select = function() end })
        "#,
        ),
        CoverageCase::Mcp => {
            runtime.snapshot.mcp.servers = (0..items).map(|i| serde_json::from_value(serde_json::json!({
                "name":format!("MCP_VISIBLE_{i}"), "state":"ready", "scope":"project", "transport":"stdio",
                "target":"synthetic-mcp", "tools":["synthetic_tool"]
            })).unwrap()).collect();
            runtime
                .execute_command("/mcp", "s-1".to_string())
                .await
                .unwrap();
        }
        CoverageCase::Theme => coverage_lua(runtime, r#"rb.ui.theme.set_theme("tokyo-night")"#),
        // Three `rb.ui.win` windows, one per redraw mode: a focused list that
        // re-renders on its key, a status float that follows the snapshot, and
        // a manual help box that renders once.
        CoverageCase::KitWin => coverage_lua(
            runtime,
            r#"
            coverage_kit_renders, coverage_kit_selected = 0, 1
            local function rows(ctx)
                coverage_kit_renders = coverage_kit_renders + 1
                local out = {}
                for i = 1, math.min(coverage_item_count, ctx.area.height) do
                    local mark = i == coverage_kit_selected and "> " or "  "
                    out[#out + 1] = { kind = "text", text = mark .. "KIT_ROW_" .. i }
                end
                return { kind = "vstack", children = out }
            end
            rb.ui.win.open({ title = "KIT_WIN_VISIBLE", width = "60%", height = "60%",
                footer = "keys", render = rows,
                keys = { j = { function() coverage_kit_selected = coverage_kit_selected + 1 end, desc = "down" } } })
            rb.ui.win.open({ focusable = false, anchor = "NE", width = 30, height = 3, zindex = 200,
                render = function(ctx)
                    coverage_kit_renders = coverage_kit_renders + 1
                    return "KIT_STATUS " .. #ctx.state.transcript.messages
                end })
            rb.ui.win.open({ redraw = "manual", enter = false, anchor = "SW", width = 40, height = 6,
                title = "KIT_HELP", render = function()
                    coverage_kit_renders = coverage_kit_renders + 1
                    return "KIT_HELP_BODY"
                end })
        "#,
        ),
        _ => {}
    }
    runtime.pump_ui_effects().await.expect("coverage effects");
}

// The measured mutation stays separate from setup and validation.
async fn coverage_update(runtime: &mut TuiRuntime, case: CoverageCase) {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    match case {
        CoverageCase::Jobs => {
            runtime.handle_key(key(KeyCode::Down)).await.unwrap();
        }
        CoverageCase::Mcp => {
            runtime.handle_key(key(KeyCode::Down)).await.unwrap();
        }
        CoverageCase::Turns | CoverageCase::Files => {
            runtime.handle_key(key(KeyCode::Char('V'))).await.unwrap();
            runtime.handle_key(key(KeyCode::Down)).await.unwrap();
        }
        CoverageCase::Picker | CoverageCase::Palette => {
            runtime
                .handle_key(key(KeyCode::Char(if case == CoverageCase::Picker {
                    'P'
                } else {
                    'e'
                })))
                .await
                .unwrap();
            runtime.handle_key(key(KeyCode::Down)).await.unwrap();
        }
        // The window is focused, so its hosted picker takes the keys: the
        // query gains a character (one every label holds) and the selection
        // moves, both painted through the nodes on the next frame.
        CoverageCase::PickerNodes | CoverageCase::KitPick => {
            runtime.handle_key(key(KeyCode::Char('E'))).await.unwrap();
            runtime.handle_key(key(KeyCode::Down)).await.unwrap();
        }
        CoverageCase::Teams => {
            runtime.snapshot.teams.messages[0]["text"] = serde_json::json!("TEAM_MESSAGE_UPDATED");
        }
        CoverageCase::Theme => {
            coverage_lua(runtime, r#"rb.ui.theme.set_theme("one-light")"#);
            runtime.pump_ui_effects().await.unwrap();
        }
        CoverageCase::KitWin => {
            runtime.handle_key(key(KeyCode::Char('j'))).await.unwrap();
        }
        CoverageCase::KitPrompt => {
            runtime.handle_key(key(KeyCode::Char('x'))).await.unwrap();
        }
        _ => {}
    }
}

fn coverage_validate_update(runtime: &TuiRuntime, case: CoverageCase) {
    match case {
        // /jobs, /mcp and the rewind picker are kit windows.
        CoverageCase::Jobs | CoverageCase::Mcp | CoverageCase::Turns => {
            assert_eq!(runtime.lua_ui.windows.wins.len(), 1);
        }
        CoverageCase::PickerNodes | CoverageCase::KitPick => {
            let picker = runtime.lua_ui.overlays.first().unwrap();
            assert_eq!(picker.query, "E");
            assert_eq!(picker.selected, 1);
        }
        CoverageCase::Files => {
            let picker = runtime.lua_ui.overlays.first().unwrap();
            assert_eq!(picker.query, "V");
            assert_eq!(picker.selected, 1);
            // The list was built once, at the open: typing filtered it in
            // Rust. This is the line that pins "per keystroke stays
            // native" — raise `RB_UI_COVERAGE_ITEMS` to 50_000 and the
            // counter still reads 1.
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return coverage_files_built")
                    .unwrap(),
                serde_json::json!(1)
            );
        }
        CoverageCase::Theme => {
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return rb.ui.theme.active()")
                    .unwrap(),
                serde_json::json!("one-light")
            );
        }
        CoverageCase::KitWin => {
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return coverage_kit_selected")
                    .unwrap(),
                serde_json::json!(2)
            );
        }
        CoverageCase::KitPrompt => {
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return { coverage_kit_prompt, coverage_kit_changes }")
                    .unwrap(),
                serde_json::json!([1, 1]),
                "typing renders nothing and fires one change"
            );
        }
        _ => {}
    }
}

fn coverage_validate(
    runtime: &TuiRuntime,
    terminal: &ratatui::Terminal<TestBackend>,
    case: CoverageCase,
) {
    validate_frame(runtime);
    let shown: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    let markers: &[&str] = match case {
        CoverageCase::PredicateOne | CoverageCase::PredicateSeveral => &["GATE_VISIBLE"],
        CoverageCase::Sidebars => &["TODO_VISIBLE", "AGENT_VISIBLE"],
        CoverageCase::Palette => &["Commands", "/"],
        CoverageCase::Picker => &["COVERAGE_PICKER", "PICKER_ITEM"],
        // The picker paints no title of its own: the window's title and the
        // query line (with its match count) stand in for it.
        CoverageCase::PickerNodes => &["PICKER_NODES_VISIBLE", "NODES_ITEM_"],
        CoverageCase::KitPick => &["COVERAGE_KIT_PICK", "KIT_PICK_ITEM_"],
        CoverageCase::Approval => &["module_9999", "do_thing", "a always"],
        CoverageCase::Plugin => &[
            "PLUGIN_PANEL",
            "PLUGIN_STATUS",
            "PLUGIN_CONTENT",
            "PLUGIN_EFFECT",
        ],
        CoverageCase::Jobs => &["JOB_VISIBLE", "JOB_COMMAND"],
        CoverageCase::Teams => &["TEAM_VISIBLE", "TEAM_MESSAGE"],
        CoverageCase::Turns => &["TURN_VISIBLE"],
        CoverageCase::Files => &["COVERAGE_FILES", "FILE_VISIBLE"],
        CoverageCase::Mcp => &["MCP_VISIBLE", "synthetic-mcp"],
        CoverageCase::Resize | CoverageCase::Theme => &[],
        CoverageCase::KitWin => &[
            "KIT_WIN_VISIBLE",
            "KIT_ROW_1",
            "KIT_STATUS",
            "KIT_HELP_BODY",
        ],
        CoverageCase::KitDialog => &["COVERAGE_KIT_DIALOG", "KIT_DIALOG_VISIBLE"],
        CoverageCase::KitPrompt => &["COVERAGE_KIT_PROMPT", "KIT_PROMPT_VALUE"],
    };
    for marker in markers {
        assert!(
            shown.contains(marker),
            "coverage feature not visible: {marker}"
        );
    }
    let counter = match case {
        CoverageCase::PredicateOne | CoverageCase::PredicateSeveral => Some("coverage_predicates"),
        CoverageCase::Picker => Some("coverage_items"),
        CoverageCase::PickerNodes => Some("coverage_nodes_renders"),
        CoverageCase::KitPick => Some("coverage_kit_pick_items"),
        CoverageCase::KitWin => Some("coverage_kit_renders"),
        CoverageCase::KitDialog => Some("coverage_kit_dialog"),
        CoverageCase::KitPrompt => Some("coverage_kit_prompt"),
        _ => None,
    };
    if let Some(counter) = counter {
        assert!(
            runtime
                .lua
                .eval_json(&format!("return {counter}"))
                .unwrap()
                .as_u64()
                .unwrap()
                > 0
        );
    }
    if case == CoverageCase::Plugin {
        assert_eq!(
            runtime
                .lua
                .eval_json(
                    "return coverage_panel > 0 and coverage_segment > 0 and coverage_content > 0"
                )
                .unwrap(),
            serde_json::json!(true)
        );
        assert_eq!(runtime.surface.input.text, "PLUGIN_EFFECT");
    }
}

// Independent keys intentionally cannot alter long_session_frame_cost's settings.
// RB_UI_COVERAGE_{TURNS,ITEMS,SAMPLES,REPETITIONS,WIDTH,HEIGHT,SCENARIOS}.
// ITEMS >= 2; synthetic list payloads do not imply disk scanning or service calls.
#[tokio::test]
#[ignore = "manual UI coverage profiling; content-free RB_FRAME_BENCH records"]
async fn ui_coverage_frame_cost() {
    let turns =
        counts(&std::env::var("RB_UI_COVERAGE_TURNS").unwrap_or_else(|_| "10,150,1500".into()))
            .unwrap();
    let cases = std::env::var("RB_UI_COVERAGE_SCENARIOS")
        .map(|v| coverage_cases(&v).unwrap())
        .unwrap_or_else(|_| CoverageCase::ALL.to_vec());
    let items = setting("RB_UI_COVERAGE_ITEMS", 100);
    assert!(items >= 2, "coverage items must be at least two");
    let samples = setting("RB_UI_COVERAGE_SAMPLES", 10);
    let repetitions = setting("RB_UI_COVERAGE_REPETITIONS", 1);
    let width = u16::try_from(setting("RB_UI_COVERAGE_WIDTH", 120)).unwrap();
    let height = u16::try_from(setting("RB_UI_COVERAGE_HEIGHT", 40)).unwrap();
    assert!(
        width >= 100 && height >= 40,
        "coverage requires at least 100x40"
    );
    for turns in turns {
        let messages = session(turns);
        for repetition in 0..repetitions {
            for &case in &cases {
                let mut metrics: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
                let mut rows = 0;
                for _ in 0..samples {
                    let (_dir, mut runtime, _rx) = make_runtime().await;
                    install_error_probe(&runtime);
                    runtime.snapshot.transcript.messages = messages.clone();
                    coverage_setup(&mut runtime, case, items).await;
                    let mut terminal =
                        ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                    for _ in 0..3 {
                        draw(&mut terminal, &mut runtime);
                        coverage_validate(&runtime, &terminal, case);
                    }
                    let start = Instant::now();
                    coverage_update(&mut runtime, case).await;
                    if case == CoverageCase::Plugin {
                        coverage_lua(&runtime, r#"rb.ui.input.set("PLUGIN_EFFECT")"#);
                        runtime
                            .pump_ui_effects()
                            .await
                            .expect("timed plugin effect");
                    }
                    if case == CoverageCase::Resize {
                        terminal.backend_mut().resize(width - 10, height - 2);
                        terminal
                            .resize(Rect::new(0, 0, width - 10, height - 2))
                            .unwrap();
                    }
                    let handler = start.elapsed().as_micros() as u64;
                    let paint = Instant::now();
                    draw(&mut terminal, &mut runtime);
                    let draw_us = paint.elapsed().as_micros() as u64;
                    let total = start.elapsed().as_micros() as u64;
                    let t = runtime.last_frame_timing;
                    coverage_validate_update(&runtime, case);
                    coverage_validate(&runtime, &terminal, case);
                    for (name, value) in [
                        ("handler_draw_us", total),
                        ("handler_us", handler),
                        ("draw_us", draw_us),
                        ("search_us", t.search_us),
                        ("layout_predicates_us", t.layout_predicates_us),
                        ("state_build_us", t.state_build_us),
                        ("ctx_us", t.ctx_us),
                        ("lua_us", t.lua_us),
                        ("node_us", t.node_us),
                        ("widget_us", t.widget_us),
                        ("state_us", t.state_us),
                        ("lookup_us", t.lookup_us),
                        ("store_us", t.store_us),
                        ("panels_render_us", t.panels_render_us),
                    ] {
                        metrics.entry(name).or_default().push(value);
                    }
                    rows = total_rows(&runtime);
                }
                let metrics: BTreeMap<_, _> =
                    metrics.into_iter().map(|(k, v)| (k, summary(v))).collect();
                println!(
                    "RB_FRAME_BENCH {}",
                    serde_json::json!({
                        "schema_version":1, "workload":"ui_coverage", "scenario":case.name(),
                        "message_count":messages.len() + usize::from(case == CoverageCase::Approval),
                        "rows":rows, "width":width, "height":height, "sample_count":samples,
                        "repetition":repetition, "metrics":metrics, "diagnostics":0, "render_failures":0,
                        "backend":"TestBackend", "renderer_error_probe":true, "warmup_draws":3,
                        "coverage_version":2, "kit_window_count":match case { CoverageCase::KitWin => 3, CoverageCase::KitDialog | CoverageCase::KitPrompt => 1, _ => 0 }, "predicate_count":case.predicates(), "coverage_items":items,
                        "todo_count":if case == CoverageCase::Sidebars {items} else {0},
                        "agent_count":if case == CoverageCase::Sidebars {items} else {0},
                        "picker_item_count":if matches!(case, CoverageCase::Picker | CoverageCase::PickerNodes | CoverageCase::KitPick | CoverageCase::Turns | CoverageCase::Files) {items} else {0},
                        "job_count":if case == CoverageCase::Jobs {items} else {0},
                        "job_running_count":usize::from(case == CoverageCase::Jobs),
                        "team_count":usize::from(case == CoverageCase::Teams),
                        "team_message_count":if case == CoverageCase::Teams {items} else {0},
                        "mcp_server_count":if case == CoverageCase::Mcp {items} else {0},
                        "theme_from":if case == CoverageCase::Theme {"tokyo-night"} else {"unchanged"},
                        "theme_to":if case == CoverageCase::Theme {"one-light"} else {"unchanged"},
                        "list_source":"synthetic_payload", "update_version":1,
                        "target_width":if case == CoverageCase::Resize {width - 10} else {width},
                        "target_height":if case == CoverageCase::Resize {height - 2} else {height},
                    })
                );
            }
        }
    }
}

#[tokio::test]
async fn coverage_scenarios_are_visible() {
    for case in CoverageCase::ALL {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        install_error_probe(&runtime);
        runtime.snapshot.transcript.messages = session(1);
        coverage_setup(&mut runtime, case, 4).await;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
        for _ in 0..3 {
            draw(&mut terminal, &mut runtime);
            coverage_validate(&runtime, &terminal, case);
        }
        let before = terminal.backend().buffer().clone();
        let kit_renders = || {
            runtime
                .lua
                .eval_json("return coverage_kit_renders")
                .unwrap()
        };
        if case == CoverageCase::KitWin {
            assert_eq!(
                kit_renders(),
                serde_json::json!(3),
                "idle frames paint the cached nodes of all three windows"
            );
        }
        coverage_update(&mut runtime, case).await;
        draw(&mut terminal, &mut runtime);
        coverage_validate_update(&runtime, case);
        coverage_validate(&runtime, &terminal, case);
        if case == CoverageCase::KitWin {
            assert_eq!(
                runtime
                    .lua
                    .eval_json("return coverage_kit_renders")
                    .unwrap(),
                serde_json::json!(4),
                "only the window whose key ran renders again"
            );
        }
        if case == CoverageCase::Theme {
            assert_ne!(
                &before,
                terminal.backend().buffer(),
                "theme change did not invalidate the painted frame"
            );
        }
        if case == CoverageCase::Teams {
            let shown: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(shown.contains("TEAM_MESSAGE_UPDATED"));
        }
        if case == CoverageCase::Picker {
            runtime
                .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .await
                .unwrap();
            assert!(
                runtime
                    .lua
                    .eval_json("return coverage_choice")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .starts_with("PICKER_ITEM_")
            );
        }
        if case == CoverageCase::Resize {
            terminal.backend_mut().resize(110, 38);
            terminal.resize(Rect::new(0, 0, 110, 38)).unwrap();
            draw(&mut terminal, &mut runtime);
            coverage_validate(&runtime, &terminal, case);
            assert_eq!(terminal.backend().buffer().area, Rect::new(0, 0, 110, 38));
        }
    }
}

#[test]
fn benchmark_record_loader_never_echoes_record_content_in_an_error() {
    // A load error names a line, never the record or serde's message: either
    // can hold a private session's text.
    let msg = TranscriptMessage::user_text("private fixture");
    let input = format!(
        "{{\"t\":\"header\",\"v\":3}}\n\n{{\"t\":\"metadata\",\"extra\":true}}\n{}\n",
        serde_json::json!({"t":"msg", "m":msg})
    );
    let loaded = load_records(std::io::Cursor::new(input)).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, msg.id);
    for bad in [
        "{\"t\":\"msg\"}",
        "{\"t\":\"msg\",\"m\":\"private fixture\"}",
        "not json",
    ] {
        assert_eq!(
            load_records(std::io::Cursor::new(bad)).unwrap_err(),
            "invalid record at line 1"
        );
    }
    assert!(load_records(std::io::Cursor::new("")).is_err());
    for bad in [
        "{\"t\":\"header\",\"v\":4294967295}",
        "{\"t\":\"header\",\"v\":3}\n{\"t\":\"header\",\"v\":3}",
        "{\"t\":\"metadata\"}",
    ] {
        assert!(load_records(std::io::Cursor::new(bad)).is_err());
    }
    let replacement = TranscriptMessage::user_text("replacement");
    let input = format!(
        "{{\"t\":\"header\",\"v\":3}}\n{}\n{}\n{}\n",
        serde_json::json!({"t":"msg", "m":msg}),
        serde_json::json!({"t":"reset", "messages":[replacement]}),
        serde_json::json!({"t":"msg", "m":msg}),
    );
    let loaded = load_records(std::io::Cursor::new(input)).unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, replacement.id);
    assert_eq!(loaded[1].id, msg.id);
}

#[tokio::test]
async fn benchmark_error_probe_catches_swallowed_renderer_errors() {
    let (_dir, runtime, _rx) = make_runtime().await;
    runtime
        .lua
        .eval_json(
            r#"
        rb.ui.renderer.render = function() error("private renderer error") end
        return true
    "#,
        )
        .unwrap();
    install_error_probe(&runtime);
    let failures = runtime
        .lua
        .eval_json(
            r#"
        pcall(rb.ui.renderer.render, "content.text", {}, {})
        return _rb_bench_renderer_failures
    "#,
        )
        .unwrap();
    assert_eq!(failures, serde_json::json!(1));
}

// A tool card hook's error is caught in the hook wrapper (Rust), not by an
// outer renderer pcall: the built-in card draws below it, a successful panel
// draw with the failure recorded on the hook.
#[tokio::test]
async fn benchmark_error_probe_catches_tool_card_fallback_during_draw() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    install_error_probe(&runtime);
    runtime
        .lua
        .eval_json(
            r#"
        rb.ui.hook.set("tool.call", function()
            error("private tool-card error")
        end, { key = "benchmark_throw" })
        return true
    "#,
        )
        .unwrap();
    runtime.snapshot.transcript.messages = vec![TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "benchmark-call".into(),
            name: "benchmark_throw".into(),
            input: serde_json::json!({}),
            preview: None,
        }],
    )];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
    draw(&mut terminal, &mut runtime);
    assert!(runtime.diagnostics.all().is_empty());
    assert!(total_rows(&runtime) > 0);
    // The wrapper caught the error in Rust, so the Lua probe stays at zero
    // and the failure is visible on the hook instead.
    assert_eq!(
        runtime
            .lua
            .eval_json("return _rb_bench_renderer_failures")
            .unwrap()
            .as_u64()
            .unwrap(),
        0
    );
    let last_error = runtime
        .lua
        .eval_json(
            r#"
        for _, hook in ipairs(rb.ui.hook.list()) do
            if hook.name == "tool.call" and hook.key == "benchmark_throw" then
            return tostring(hook.last_error)
            end
        end
        return ""
    "#,
        )
        .unwrap();
    assert!(
        last_error
            .as_str()
            .is_some_and(|e| e.contains("private tool-card error")),
        "the hook's failure must be recorded: {last_error:?}"
    );
}

// Appending to a long transcript converts only the new message for Lua. The
// leading messages keep their tables, which is what keeps a tool round trip
// from costing the whole history in serialization and conversion.
#[test]
fn appending_a_message_reuses_the_lua_tables_of_the_others() {
    use crate::state::CachedSnapshot;

    fn messages(lua: &UiLuaHost, snapshot: &mut CachedSnapshot) -> mlua::Table {
        snapshot.serialized();
        let state = lua.snapshot_to_value(snapshot, "⠋").expect("state");
        let mlua::Value::Table(state) = state else {
            panic!("state is a table");
        };
        state
            .get::<mlua::Table>("transcript")
            .and_then(|transcript| transcript.get::<mlua::Table>("messages"))
            .expect("transcript.messages")
    }
    fn identity(messages: &mlua::Table, index: usize) -> *const std::ffi::c_void {
        messages
            .raw_get::<mlua::Table>(index)
            .expect("message table")
            .to_pointer()
    }

    let lua = UiLuaHost::new().unwrap();
    let mut snapshot = CachedSnapshot::default();
    snapshot.transcript.messages = session(4);
    let before = messages(&lua, &mut snapshot);

    let [prompt, ..] = turn(4);
    snapshot.transcript.messages.push(prompt);
    let after = messages(&lua, &mut snapshot);
    assert_eq!(after.raw_len(), 13);
    for index in 1..=12 {
        assert_eq!(identity(&before, index), identity(&after, index), "{index}");
    }
    let appended: mlua::Table = after.raw_get(13).unwrap();
    assert_eq!(
        appended.get::<String>("id").unwrap(),
        snapshot.transcript.messages[12].id
    );

    // A message changed in place is converted again, and so is every one
    // after it.
    snapshot.transcript.messages[10] = TranscriptMessage::user_text("edited");
    let edited = messages(&lua, &mut snapshot);
    for index in 1..=10 {
        assert_eq!(identity(&after, index), identity(&edited, index), "{index}");
    }
    for index in 11..=13 {
        assert_ne!(identity(&after, index), identity(&edited, index), "{index}");
    }
}

/// Ten open windows, each with a `scroll` node and ids for hit tests: the
/// cost of an idle frame (cached nodes) and of a frame where one window
/// renders again. Run with `--nocapture` to see the numbers.
#[tokio::test]
async fn ten_windows_with_scroll_nodes_frame_cost() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = session(1);
    coverage_lua(
        &runtime,
        r#"
        ten_renders = 0
        for n = 1, 10 do
            rb.ui.win.open({ title = "W" .. n, anchor = "NW", row = n, col = n * 4,
                width = 30, height = 8, enter = n == 10,
                render = function()
                    ten_renders = ten_renders + 1
                    local rows = {}
                    for i = 1, 40 do rows[#rows + 1] = { kind = "text", text = "w" .. n .. " row " .. i } end
                    return { kind = "scroll", id = "s" .. n, child = { kind = "vstack", id = "v" .. n, children = rows } }
                end,
                on_scroll = function() end, on_click = function() end })
        end
    "#,
    );
    runtime.pump_ui_effects().await.expect("effects");
    assert_eq!(runtime.lua_ui.windows.wins.len(), 10);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
    for _ in 0..3 {
        draw(&mut terminal, &mut runtime);
    }
    let renders = |rt: &TuiRuntime| rt.lua.eval_json("return ten_renders").unwrap();
    let settled = renders(&runtime);
    let mut idle = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        draw(&mut terminal, &mut runtime);
        idle.push(start.elapsed().as_micros());
    }
    assert_eq!(renders(&runtime), settled, "idle frames render no window");
    idle.sort_unstable();
    println!("ten_windows idle frame median_us={}", idle[idle.len() / 2]);
    let mut wheel = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        let ev = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10 * 4 + 2,
            row: 10 + 2,
            modifiers: KeyModifiers::NONE,
        };
        runtime.handle_mouse(ev).await.unwrap();
        draw(&mut terminal, &mut runtime);
        wheel.push(start.elapsed().as_micros());
    }
    wheel.sort_unstable();
    println!(
        "ten_windows wheel+draw median_us={}",
        wheel[wheel.len() / 2]
    );
}
