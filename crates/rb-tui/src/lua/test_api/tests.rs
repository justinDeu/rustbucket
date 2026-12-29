//! `rb.test.ui` end to end: a UI spec written to a temp plugin and run by
//! `run_ui_specs`.

use super::*;
use tempfile::TempDir;

fn plugin(dir: &TempDir, spec: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = dir.path().join("probe");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("plugin.json"),
        r#"{ "name": "probe", "version": "1.0.0", "api": ">=1, <2",
             "depends": { "ui": ">=1" } }"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/x_ui_spec.lua"), spec).unwrap();
    for (rel, text) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    root
}

async fn run(root: &Path, scratch: &Path) -> Report {
    run_ui_specs(UiSpecRun {
        plugin_dir: root,
        bundle: super::super::test_support::sources(Path::new("")).bundle,
        scratch,
        filter: None,
    })
    .await
}

fn assert_green(report: &Report) {
    assert!(
        report.ok(),
        "{}\n{}",
        report.summary(),
        report.failure_lines().join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shipped_panel_plugin_specs_pass() {
    for name in ["goal", "teams-ui", "todo"] {
        let scratch = tempfile::tempdir().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../runtime")
            .join(name);
        let report = run(&root, scratch.path()).await;
        assert_green(&report);
        assert!(report.passed() > 0, "{name}: no specs ran");
    }
}

/// The shipped UI specs of one runtime component, one test per file: the
/// files are independent, each builds its own UIs, and one serial test over
/// all of them was minutes of wall clock a loaded machine could stretch
/// past any bound. Each file here is its own test, so the harness paces
/// them and a failure names its file. The list test the macro also makes
/// pins the list to the directory: a spec added or renamed fails there
/// until it is named here, so no shipped spec ships unrun.
macro_rules! shipped_ui_specs {
    (
        const $files:ident of $dir:literal;
        list $list_test:ident;
        $(($test:ident, $file:literal)),* $(,)?
    ) => {
        /// Every UI spec file of the directory, in the directory's order.
        const $files: &[&str] = &[$($file),*];
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $test() {
                let scratch = tempfile::tempdir().unwrap();
                let root = Path::new(env!("CARGO_MANIFEST_DIR")).join($dir);
                let file = ui_spec_file(
                    &root,
                    super::super::test_support::sources(Path::new("")).bundle,
                    scratch.path(),
                    $file,
                )
                .await
                .unwrap_or_else(|| panic!("{}/tests has no spec named {}", $dir, $file));
                let report = Report { files: vec![file] };
                assert!(report.passed() > 0, "{}: no specs ran", $file);
                assert_green(&report);
            }
        )*

        /// The generated list above names every `*_ui_spec.lua` of the
        /// directory and nothing else.
        #[test]
        fn $list_test() {
            let root =
                std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join($dir)).unwrap();
            let listed: Vec<String> = spec_files(&root, true)
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
                .collect();
            assert_eq!(
                listed, $files,
                "{}/tests and the generated list disagree: name every file in shipped_ui_specs!",
                $dir
            );
        }
    };
}

shipped_ui_specs! {
    const SHIPPED_UI_SPEC_FILES of "../../runtime/ui";
    list the_shipped_ui_spec_list_names_every_file;
    (shipped_ui_spec_agent_calls, "agent_calls_ui_spec.lua"),
    (shipped_ui_spec_agent_list, "agent_list_ui_spec.lua"),
    (shipped_ui_spec_agent_mentions, "agent_mentions_ui_spec.lua"),
    (shipped_ui_spec_agents_surface, "agents_surface_ui_spec.lua"),
    (shipped_ui_spec_agents_view, "agents_view_ui_spec.lua"),
    (shipped_ui_spec_approval_card, "approval_card_ui_spec.lua"),
    (shipped_ui_spec_auto_review, "auto_review_ui_spec.lua"),
    (shipped_ui_spec_autocomplete, "autocomplete_ui_spec.lua"),
    (shipped_ui_spec_background_agents, "background_agents_ui_spec.lua"),
    (shipped_ui_spec_bottom_area, "bottom_area_ui_spec.lua"),
    (shipped_ui_spec_card_text, "card_text_ui_spec.lua"),
    (shipped_ui_spec_command_cleanup, "command_cleanup_ui_spec.lua"),
    (shipped_ui_spec_commands, "commands_ui_spec.lua"),
    (shipped_ui_spec_context, "context_ui_spec.lua"),
    (shipped_ui_spec_copy, "copy_ui_spec.lua"),
    (shipped_ui_spec_cost, "cost_ui_spec.lua"),
    (shipped_ui_spec_explored_gutter, "explored_gutter_ui_spec.lua"),
    (shipped_ui_spec_hl, "hl_ui_spec.lua"),
    (shipped_ui_spec_input_surface, "input_surface_ui_spec.lua"),
    (shipped_ui_spec_inspect, "inspect_ui_spec.lua"),
    (shipped_ui_spec_jobs, "jobs_ui_spec.lua"),
    (shipped_ui_spec_key_hints, "key_hints_ui_spec.lua"),
    (shipped_ui_spec_keys, "keys_ui_spec.lua"),
    (shipped_ui_spec_live_blocks, "live_blocks_ui_spec.lua"),
    (shipped_ui_spec_messages, "messages_ui_spec.lua"),
    (shipped_ui_spec_mode_notice, "mode_notice_ui_spec.lua"),
    (shipped_ui_spec_permissions, "permissions_ui_spec.lua"),
    (shipped_ui_spec_picker_model, "picker_model_ui_spec.lua"),
    (shipped_ui_spec_picker_provider, "picker_provider_ui_spec.lua"),
    (shipped_ui_spec_picker_session, "picker_session_ui_spec.lua"),
    (shipped_ui_spec_picker, "picker_ui_spec.lua"),
    (shipped_ui_spec_question_ask, "question_ask_ui_spec.lua"),
    (shipped_ui_spec_question, "question_ui_spec.lua"),
    (shipped_ui_spec_recap, "recap_ui_spec.lua"),
    (shipped_ui_spec_session_tree, "session_tree_ui_spec.lua"),
    (shipped_ui_spec_settings, "settings_ui_spec.lua"),
    (shipped_ui_spec_spawn_result, "spawn_result_ui_spec.lua"),
    (shipped_ui_spec_spinner_scrollbar, "spinner_scrollbar_ui_spec.lua"),
    (shipped_ui_spec_status, "status_ui_spec.lua"),
    (shipped_ui_spec_statusline_customize, "statusline_customize_ui_spec.lua"),
    (shipped_ui_spec_statusline_git, "statusline_git_ui_spec.lua"),
    (shipped_ui_spec_statusline, "statusline_ui_spec.lua"),
    (shipped_ui_spec_surface, "surface_ui_spec.lua"),
    (shipped_ui_spec_thinking, "thinking_ui_spec.lua"),
    (shipped_ui_spec_tool_diff, "tool_diff_ui_spec.lua"),
    (shipped_ui_spec_tool_surface, "tool_surface_ui_spec.lua"),
    (shipped_ui_spec_transcript_chrome, "transcript_chrome_ui_spec.lua"),
    (shipped_ui_spec_transcript_search, "transcript_search_ui_spec.lua"),
    (shipped_ui_spec_ui_default, "ui_default_ui_spec.lua"),
    (shipped_ui_spec_views, "views_ui_spec.lua"),
    (shipped_ui_spec_welcome, "welcome_ui_spec.lua"),
    (shipped_ui_spec_win_input, "win_input_ui_spec.lua"),
    (shipped_ui_spec_win, "win_ui_spec.lua"),
}

// The UI specs of `runtime/kit`, the kit of surfaces and pickers the
// message layer builds on, wired in the same way: one test per file, so a
// failure names its file and the harness paces them.
shipped_ui_specs! {
    const SHIPPED_KIT_UI_SPEC_FILES of "../../runtime/kit";
    list the_shipped_kit_ui_spec_list_names_every_file;
    (shipped_kit_ui_spec_components, "components_ui_spec.lua"),
    (shipped_kit_ui_spec_entry, "entry_ui_spec.lua"),
    (shipped_kit_ui_spec_kit, "kit_ui_spec.lua"),
    (shipped_kit_ui_spec_pick, "pick_ui_spec.lua"),
    (shipped_kit_ui_spec_win, "win_ui_spec.lua"),
}

const PROBE: &str = r#"
rb.ui.panel.register("probe_panel", {
  description = "A probe",
  render = function(ctx)
    return { kind = "text", text = "calls: " .. tostring((ctx.state.probe or {}).calls or 0) }
  end,
})

rb.ui.statusline.segment("probe", {
  render = function(state)
    return { text = "probe!", style = "body.dim" }
  end,
})

rb.ui.command.register("probe", {
  description = "Ask for plan mode",
  palette = true,
  during_turn = "run",
  slash = true,
  args = {},
  run = function(ctx)
    return ctx.ipc.request("SetPermissionMode", { session_id = ctx.session_id, mode = "plan" })
  end,
})
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ui_spec_renders_a_panel_runs_a_command_and_reads_what_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let root = plugin(
        &dir,
        r#"
        it("renders a panel against a state table", function()
          local u = rb.test.ui()
          local tree = u:render("probe_panel", { probe = { calls = 3 } })
          assert.equal(tree.kind, "text")
          assert.equal(tree.text, "calls: 3")
          assert.equal(u:render("probe_panel").text, "calls: 0")
        end)

        it("runs a command and tells what the UI sent", function()
          local u = rb.test.ui()
          assert.equal(#u:sent(), 0)
          u:command("/probe")
          local sent = u:sent()
          assert.equal(#sent, 1)
          assert.equal(sent[1].SetPermissionMode.mode, "plan")
        end)

        it("types text and takes it back with a key", function()
          local u = rb.test.ui()
          u:press("h i")
          assert.matches(table.concat(u:text(), "\n"), "hi")
          u:press("<BS>")
          assert.matches(table.concat(u:text("input"), "\n"), "h")
        end)

        it("reads the statusline as text", function()
          local u = rb.test.ui({ size = { width = 120, height = 24 } })
          assert.matches(u:statusline(), "shortcuts")
        end)

        it("delivers a daemon event", function()
          local u = rb.test.ui()
          u:receive({ Error = { message = "the daemon says no" } })
          local seen = false
          for _, text in ipairs(u:notifications()) do
            if text:find("the daemon says no", 1, true) then seen = true end
          end
          assert.truthy(seen)
        end)

        it("loads clean and reports a plugin that does not", function()
          local u = rb.test.ui()
          assert.same(u:diagnostics(), {})
          local broken = rb.test.ui({
            files = {
              ["bad/plugin.json"] = '{ "name": "bad", "version": "1.0.0" }',
              ["bad/ui/bad.lua"] = "error('this plugin is broken')",
            },
            plugin_dirs = { "bad" },
          })
          local diagnostics = broken:diagnostics()
          assert.equal(#diagnostics, 1)
          assert.matches(diagnostics[1].message, "this plugin is broken")
        end)

        it("passes options to a plugin and refuses what it cannot do", function()
          local u = rb.test.ui({ opts = { ["ui"] = { approval = { compact = true } } } })
          assert.truthy(u:render("statusline"))
          assert.errors(function() rb.test.ui({ grants = { "x" } }) end, "grants. is not supported")
          assert.errors(function() rb.test.ui({ opts = { nobody = {} } }) end, "no plugin .nobody.")
          assert.errors(function() u:render("no_such_panel") end, "no panel called")
          assert.errors(function() u:press("<Bogus-") end, "unterminated")
          assert.errors(function() u:refused() end, "u:refused: not available yet")
        end)
        "#,
        &[("ui/probe.lua", PROBE)],
    );
    let scratch = tempfile::tempdir().unwrap();
    let report = run(&root, scratch.path()).await;
    assert_green(&report);
    assert_eq!(report.passed(), 7);
}

/// A UI half that shows what its daemon half sent and asks it to toggle.
const CHANNEL: &str = r#"
rb.ui.panel.register("todo_panel", {
  description = "The todo list",
  render = function(ctx)
    local items = (ctx.state.plugins.todo or {}).items or {}
    return { kind = "text", text = "items: " .. #items }
  end,
})

rb.ui.on("plugin.event", function(ctx)
  if ctx.plugin == "todo" then
    rb.ui.state.set_panel("last_event", {
      name = ctx.name,
      count = ctx.payload and #ctx.payload or 0,
    })
    local held = rb.ui.plugin_state(ctx.plugin, ctx.name)
    rb.ui.state.set_panel("held_event", { count = held and #held or 0 })
  end
end)

rb.ui.command.register("todo_mode", {
  description = "Ask for plan mode",
  slash = true,
  during_turn = "run",
  args = {},
  run = function(ctx)
    return ctx.ipc.request("SetPermissionMode", { session_id = ctx.session_id, mode = "plan" })
  end,
})

rb.ui.command.register("todo_toggle", {
  description = "Toggle an item",
  slash = true,
  during_turn = "run",
  args = {},
  run = function(ctx)
    rb.ui.request("todo", "toggle", { index = 3 }, {
      on_reply = function(reply, err)
        rb.ui.state.set_panel("toggle_result", { reply = reply, err = err })
      end,
    })
    return nil
  end,
})
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ui_spec_shows_what_the_daemon_half_sent_and_answers_the_requests_it_made() {
    let dir = tempfile::tempdir().unwrap();
    let root = plugin(
        &dir,
        r#"
        local function items(u)
          return u:render("todo_panel").text
        end

        it("keeps the latest payload per name and clears it with nil", function()
          local u = rb.test.ui()
          assert.equal(items(u), "items: 0")
          u:plugin_event("todo", "items", { { text = "a" }, { text = "b" } })
          assert.equal(items(u), "items: 2")
          assert.same(u:eval("return rb.ui.plugin_state('todo', 'items')"), { { text = "a" }, { text = "b" } })
          u:plugin_event("todo", "items", { { text = "c" } })
          assert.equal(items(u), "items: 1")
          u:plugin_event("todo", "items", nil)
          assert.equal(items(u), "items: 0")
          assert.equal(u:eval("return rb.ui.plugin_state('todo', 'items')"), nil)
        end)

        it("shows the set the daemon sends when the UI attaches, and drops the old one", function()
          local u = rb.test.ui()
          u:plugin_event("todo", "items", { { text = "stale" }, { text = "stale" } })
          u:receive({ AttachAccepted = { session_id = "s-1", transcript = {}, is_input_owner = true } })
          assert.equal(items(u), "items: 0")
          u:receive({ Plugin = { session_id = "s-1", plugin = "todo", name = "items",
                                 payload = { { text = "fresh" } } } })
          assert.equal(items(u), "items: 1")
          u:receive({ Plugin = { session_id = "another", plugin = "todo", name = "items",
                                 payload = {} } })
          assert.equal(items(u), "items: 1", "a payload of another session is not shown")
        end)

        it("tells the plugin.event handlers of each payload, the set sent on attach included", function()
          local u = rb.test.ui()
          local function last() return u:eval("return rb.ui.state.get_panel('last_event')") end
          assert.equal(last(), nil)
          u:plugin_event("todo", "items", { { text = "a" }, { text = "b" } })
          assert.same(last(), { name = "items", count = 2 })
          u:plugin_event("git", "branch", "main")
          assert.same(last(), { name = "items", count = 2 }, "a handler of another plugin's payload does nothing")
          u:receive({ AttachAccepted = { session_id = "s-1", transcript = {}, is_input_owner = true } })
          u:receive({ Plugin = { session_id = "s-1", plugin = "todo", name = "summary", payload = { 1 } } })
          assert.same(last(), { name = "summary", count = 1 })
          u:plugin_event("todo", "summary", nil)
          assert.same(last(), { name = "summary", count = 0 }, "clearing a name is an event too")
        end)

        it("lets a plugin.event handler read the payload that woke it with rb.ui.plugin_state", function()
          local u = rb.test.ui()
          local function held() return u:eval("return rb.ui.state.get_panel('held_event')") end
          u:plugin_event("todo", "items", { { text = "a" }, { text = "b" } })
          assert.same(held(), { count = 2 })
          u:plugin_event("todo", "items", { { text = "c" } })
          assert.same(held(), { count = 1 }, "the new payload, not the one before it")
          u:plugin_event("todo", "items", nil)
          assert.same(held(), { count = 0 })
        end)

        it("sends a request and hands the reply to its callback", function()
          local u = rb.test.ui()
          u:command("/todo_toggle")
          local sent = u:sent()
          assert.equal(#sent, 1)
          local request = sent[1].PluginRequest
          assert.equal(request.plugin, "todo")
          assert.equal(request.method, "toggle")
          assert.equal(request.params.index, 3)
          assert.equal(request.session_id, "s-1")
          u:reply(1, { done = true })
          local result = u:eval("return rb.ui.state.get_panel('toggle_result')")
          assert.equal(result.reply.done, true)
          assert.equal(result.err, nil)
        end)

        it("hands an error to the callback and refuses a reply to nothing", function()
          local u = rb.test.ui()
          u:command("/todo_toggle")
          u:reply(1, nil, "[todo] rpc:toggle: no such item")
          local result = u:eval("return rb.ui.state.get_panel('toggle_result')")
          assert.equal(result.err, "[todo] rpc:toggle: no such item")
          assert.errors(function() u:reply(5, {}) end, "the UI sent 1 requests, not 5")
          assert.errors(function() u:reply(0, {}) end, "the UI sent 1 requests")
          u:command("/todo_mode")
          assert.errors(function() u:reply(2, {}) end, "is not a plugin request")
        end)
        "#,
        &[("ui/probe.lua", CHANNEL)],
    );
    let scratch = tempfile::tempdir().unwrap();
    let report = run(&root, scratch.path()).await;
    assert_green(&report);
    assert_eq!(report.passed(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_frame_inspection_and_checked_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = plugin(
        &dir,
        r#"
      it("captures composed clipped rows and orders input", function()
        local u = rb.test.ui({ size = { width = 12, height = 3 } })
        local tree = u:render("probe_panel")
        local f = u:frame()
        assert.equal(f.width, 12)
        assert.equal(f.height, 3)
        assert.equal(#f.cells, 36)
        assert.falsy(f.cursor)
        assert.equal(#f.regions, 1)
        assert.equal(f.regions[1].id, "probe_panel")
        local function row(frame, y)
          local s = ""
          for x = 1, frame.width do s = s .. frame.cells[(y-1)*frame.width+x].symbol end
          return s
        end
        assert.matches(row(f, 1), "界")
        assert.matches(row(f, 3), "LAST ROW")
        u:resize(7, 3)
        local narrow = u:frame()
        assert.equal(narrow.width, 7)
        assert.matches(row(narrow, 3), "LAST RO")
        assert.truthy(narrow.frame_id > f.frame_id)
        assert.truthy(narrow.action_id > f.action_id)
        assert.errors(function() u:press("x", f) end, "stale UI frame")
        u:press("x", narrow)
        assert.errors(function() u:press("x", narrow) end, "stale UI frame")
        assert.equal(u:frame().action_id, narrow.action_id + 1)
        u:paste("hello\r\nworld")
        assert.equal(u:frame().action_id, narrow.action_id + 2)
        assert.equal(#u:sent(), 0)
        local before_submit = u:frame()
        u:press("<CR>", before_submit)
        local submitted = #u:sent()
        assert.truthy(submitted > 0)
        assert.errors(function() u:press("<CR>", before_submit) end, "stale UI frame")
        assert.equal(#u:sent(), submitted)
        assert.errors(function() u:resize(501, 3) end, "UI size")
        assert.errors(function() rb.test.ui({size={width=65535,height=65535}}) end, "UI size")
      end)
      it("inspects the final picker filter cursor without changing the frame", function()
        local u = rb.test.ui({size={width=100,height=30}, files={["query.txt"]="picker regression"}})
        u:eval('rb.ui.layout.activate("default")')
        u:resize(100, 30)
        u:paste("normal")
        local input = u:frame()
        assert.truthy(input.cursor)
        local function after_text(f, text)
          for y = 0, f.height - 1 do
            local row = ""
            for x = 0, f.width - 1 do
              row = row .. f.cells[y*f.width+x+1].symbol
            end
            local start = row:find(text, 1, true)
            if start then return utf8.len(row:sub(1, start - 1)) + utf8.len(text), y end
          end
          error("missing filter text: " .. text)
        end
        local input_x, input_y = after_text(input, "normal")
        assert.equal(input.cursor.x, input_x)
        assert.equal(input.cursor.y, input_y)
        -- A `rb.ui.kit.pick` window: where a native picker moves the
        -- terminal cursor, its query line paints a reversed block after
        -- the text, and the terminal cursor stays off the row. Reading
        -- the frame twice changes nothing.
        local function check_block_filter(text)
          local f = u:frame()
          local x, y = after_text(f, text)
          local block = f.cells[y * f.width + x + 1]
          assert.truthy(block.modifiers % 128 >= 64, "the query draws its block cursor")
          assert.truthy(f.cursor == nil or f.cursor.y ~= y)
          local again = u:frame()
          assert.same(again.cells, f.cells)
          assert.same(again.regions, f.regions)
          assert.equal(again.instance_id, f.instance_id)
          assert.equal(again.frame_id, f.frame_id)
          assert.equal(again.action_id, f.action_id)
          u:press("<Esc>")
        end
        u:command("/sessions")
        u:press("q")
        -- The session picker is a kit.pick window.
        check_block_filter("\u{203a} q")
        u:command("/rewind")
        u:receive({TurnList={session_id="s-1",revision=1,turns={
          {message_id="m1",index=1,created_at=0,preview="query",prompt="query",removed_messages=2}
        }}})
        u:press("q")
        check_block_filter("› q")
        u:command("/model")
        u:receive({ModelList={provider="test",models={"test/query"},current="test/query"}})
        u:press("q")
        -- Locate the model search prefix rather than a matching list entry:
        -- the model picker is a kit.pick window too.
        check_block_filter("› q")
        u:eval('rb.ui.layout.activate("probe")')
        u:resize(100, 30)
        assert.falsy(u:frame().cursor)
      end)
      it("inspects overlays and final sidebar rectangles", function()
        local u = rb.test.ui({size={width=100,height=30}})
        u:eval('rb.ui.layout.activate("default")')
        u:resize(100, 30)
        local f = u:frame()
        local panels = {}
        for _, r in ipairs(f.regions) do
          if r.kind == "panel" then panels[r.id] = r end
          assert.truthy(r.x + r.width <= f.width)
          assert.truthy(r.y + r.height <= f.height)
        end
        assert.truthy(panels.transcript)
        assert.truthy(panels.input)
        assert.truthy(f.cursor)
        local text = string.rep("wrapped Unicode 界 é transcript words ", 300) .. "\nTAIL-RENDERED"
        u:receive({AttachAccepted={session_id="s-1", is_input_owner=true, transcript={
          {id="long",role="Assistant",created_at=0,content={{type="text",text=text}}}
        }}})
        local tail = u:frame()
        local visible = ""
        for _, cell in ipairs(tail.cells) do visible = visible .. cell.symbol end
        assert.matches(visible, "TAIL%-RENDERED")
        u:resize(60, 20)
        local wrapped = u:frame()
        local narrow_text = ""
        for _, cell in ipairs(wrapped.cells) do narrow_text = narrow_text .. cell.symbol end
        assert.matches(narrow_text, "TAIL%-RENDERED")
        assert.truthy(wrapped.frame_id > tail.frame_id)
        u:command("/help")
        local overlay = u:frame()
        -- /help is a `rb.ui.kit.pick` window now: its region is a window.
        local seen = false
        for _, r in ipairs(overlay.regions) do
          if r.kind == "window" then seen = true end
        end
        assert.truthy(seen)
        assert.truthy(overlay.frame_id > f.frame_id)
      end)
    "#,
        &[(
            "ui/probe.lua",
            r#"
      rb.ui.panel.register("probe_panel", {
        render = function()
          return { kind = "vstack", children = {
            {kind="line", spans={{text="界 a very long unwrapped row"}}},
            {kind="line", spans={{text="second"}}},
            {kind="line", spans={{text="LAST ROW"}}},
          }}
        end,
      })
      rb.ui.layout.register("probe", { root={direction="vertical", children={{panel="probe_panel",grow=1}}} })
      rb.ui.layout.activate("probe")
    "#,
        )],
    );
    let scratch = tempfile::tempdir().unwrap();
    let report = run(&root, scratch.path()).await;
    assert_green(&report);
    assert_eq!(report.passed(), 3);
}
