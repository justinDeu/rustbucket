//! `rb.test` end to end: a spec file written to a temp plugin, run by
//! `run_plugin_specs`.

use super::*;
use rb_testing::TestDir;

/// A plugin directory with `plugin.json` and the spec `body` as
/// `tests/x_spec.lua`.
fn plugin(dir: &TestDir, name: &str, spec: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = dir.create_dir(name);
    std::fs::write(
        root.join("plugin.json"),
        format!(r#"{{ "name": "{name}", "version": "1.0.0", "api": ">=1, <2" }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/x_spec.lua"), spec).unwrap();
    for (rel, text) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    root
}

async fn run(root: &Path, scratch: &Path) -> Report {
    run_plugin_specs(SpecRun {
        plugin_dir: root,
        bundled: crate::testing::bundled_plugins(),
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
async fn a_scripted_turn_answers_and_the_request_is_captured() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        describe("a session", function()
          it("answers a scripted turn", function()
            -- The runtime's skills note would join the turn's messages.
            local s = rb.test.session({ init = "rb.opt.rustbucket = { enabled = false }" })
            local result = s:turn("hello there", { { { text = "hi back" } } })
            assert.equal(result.stop_reason, "end_turn")
            assert.equal(#result.messages, 2)
            assert.equal(result.messages[1].role, "user")
            assert.equal(result.messages[2].role, "assistant")
            assert.equal(result.messages[2].content[1].text, "hi back")
            assert.equal(result.unused_responses, 0)
            local requests = s:requests()
            assert.equal(#requests, 1)
            local last = requests[1].messages[#requests[1].messages]
            assert.equal(last.role, "user")
            assert.truthy(#requests[1].tools > 0)
            assert.truthy(#requests[1].system > 0)
          end)
        end)
        "#,
        &[],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_call_runs_through_a_fake_process_and_a_denied_one_does_not() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("runs a faked shell command after approval", function()
          local seen
          rb.test.process.fake("echo", function(spec)
            seen = spec
            return { stdout = "faked output\n" }
          end)
          local s = rb.test.session({ mode = "regular" })
          local result = s:turn("run it", {
            { { tool = "shell", input = { command = "echo real" }, id = "t1" } },
            { { text = "done" } },
          })
          assert.equal(result.stop_reason, "end_turn")
          assert.equal(#result.tool_results, 1)
          assert.matches(result.tool_results[1].output, "faked output")
          assert.equal(result.tool_results[1].tool_use_id, "t1")
          assert.equal(seen.command, "echo real")
        end)

        it("refuses a program nobody faked", function()
          local s = rb.test.session({ mode = "regular" })
          local result = s:turn("run it", {
            { { tool = "shell", input = { command = "echo real" } } },
            { { text = "done" } },
          })
          assert.equal(result.tool_results[1].is_error, true)
          assert.matches(result.tool_results[1].output, "did not fake")
        end)

        it("lets an allowed program run for real", function()
          rb.test.process.allow_real({ "echo" })
          local s = rb.test.session({ mode = "regular" })
          local result = s:turn("run it", {
            { { tool = "shell", input = { command = "echo really" } } },
            { { text = "done" } },
          })
          assert.matches(result.tool_results[1].output, "really")
        end)

        it("denies what the spec does not approve", function()
          rb.test.process.fake("echo", function() return { stdout = "no" } end)
          local s = rb.test.session({ mode = "regular" })
          local result = s:turn("run it", {
            { { tool = "shell", input = { command = "echo x" } } },
            { { text = "never reached" } },
          }, { approve = "none" })
          assert.equal(result.stop_reason, "denied")
          assert.equal(result.unused_responses, 1)
        end)

        it("approves only the named tools", function()
          rb.test.process.fake("echo", function() return { stdout = "ran" } end)
          local s = rb.test.session({ mode = "regular", files = { ["a.txt"] = "x" } })
          local result = s:turn("go", {
            { { tool = "shell", input = { command = "echo x" } } },
            { { text = "ok" } },
          }, { approve = { "shell" } })
          assert.equal(result.stop_reason, "end_turn")
          assert.matches(result.tool_results[1].output, "ran")
        end)
        "#,
        &[],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eval_fire_and_the_plugin_under_test_see_one_session() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("loads the plugin and fires its handler", function()
          local s = rb.test.session()
          local plugins = s:plugins()
          local names = {}
          for _, p in ipairs(plugins) do names[p.name] = p end
          assert.truthy(names.probe, "the plugin under test is loaded")
          assert.equal(names.probe.origin.kind, "session")
          assert.truthy(names.permissions, "bundled plugins are there too")
          local answers = s:fire("tool.call", { tool = "shell", tool_use_id = "x", input = { command = "ls" } })
          assert.equal(#answers, 1)
          assert.equal(answers[1].reason, "probe says no to shell")
        end)

        it("reads the permission modes", function()
          local s = rb.test.session()
          local rules = s:eval("return rb.permissions.get_mode('plan'):clone().rules")
          assert.truthy(#rules > 0)
        end)

        it("sees a failing handler as an error", function()
          local s = rb.test.session()
          assert.errors(function()
            s:fire("prompt.submit", { text = "x" })
          end, "boom")
        end)

        it("lists the tools the model is offered", function()
          local s = rb.test.session()
          local names = {}
          for _, tool in ipairs(s:tools()) do names[tool.name] = true end
          assert.truthy(names.shell)
          assert.truthy(names.read_file)
        end)
        "#,
        &[(
            "plugin/probe.lua",
            r#"
            rb.on("tool.call", function(ctx)
              return { decision = "deny", reason = "probe says no to " .. ctx.tool }
            end)
            rb.on("prompt.submit", function(ctx)
              error("boom")
            end)
            "#,
        )],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_spec_names_its_file_line_and_test() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        "it('adds', function()\n  assert.equal(1 + 1, 3)\nend)\nit('calls a bad option', function()\n  rb.test.session({ nope = 1 })\nend)\n",
        &[],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert!(!report.ok());
    let lines = report.failure_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].ends_with("x_spec.lua:2: adds: expected 3, got 2"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1]
            .contains("x_spec.lua:5: calls a bad option: rb.test.session: unknown option `nope`"),
        "{}",
        lines[1]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes_patches_and_the_session_lifecycle() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("delivers a note the plugin injects", function()
          -- The runtime's skills note would be one more.
          local s = rb.test.session({ init = "rb.opt.rustbucket = { enabled = false }" })
          local result = s:turn("hi", { { { text = "ok" } } })
          assert.equal(#result.notes, 1)
          local note = result.notes[1]
          assert.equal(note.source, "plugin:probe")
          assert.equal(note.key, "probe.date")
          assert.equal(note.text, "A fact.")
          assert.equal(#s:notes(), 1)
          local sent = s:requests()[1]
          local seen = false
          for _, message in ipairs(sent.messages) do
            if message.role == "note" then seen = true end
          end
          assert.truthy(seen, "the request carries the note message")
        end)

        it("lists what a tool.result hook changed", function()
          rb.test.process.fake("echo", function() return { stdout = "original" } end)
          local s = rb.test.session({ mode = "regular" })
          s:turn("go", {
            { { tool = "shell", input = { command = "echo x" }, id = "c1" } },
            { { text = "ok" } },
          })
          local patches = s:patches()
          assert.equal(#patches, 1)
          assert.equal(patches[1].tool_use_id, "c1")
          assert.equal(patches[1].change, "append")
          assert.matches(patches[1].owner, "^plugin:probe")
        end)

        it("names a turn that scripted too few responses", function()
          local s = rb.test.session()
          assert.errors(function() s:turn("hi", {}) end, "no response left for request 1")
        end)

        it("deletes a session", function()
          local s = rb.test.session()
          s:turn("hi", { { { text = "ok" } } })
          s:delete()
          assert.errors(function() s:turn("again", { { { text = "ok" } } }) end, "closed")
        end)

        it("switches mode, reloads and closes", function()
          local s = rb.test.session({ mode = "plan" })
          s:set_mode("regular")
          s:reload()
          assert.errors(function() s:set_mode("no-such-mode") end, "unknown permission mode")
          s:close()
          assert.errors(function() s:turn("hi", {}) end, "closed")
        end)

        it("writes files and a git repository", function()
          local s = rb.test.session({
            files = { ["src/a.txt"] = "alpha", ["b.txt"] = "beta" },
            git = true,
          })
          assert.equal(rb.test.fs.read("src/a.txt"), "alpha")
          assert.equal(rb.test.fs.read("missing.txt"), nil)
          rb.test.fs.write("deep/c.txt", "gamma")
          assert.equal(rb.test.fs.read("deep/c.txt"), "gamma")
          assert.errors(function() rb.test.fs.write("../escape", "x") end, "leaves the test workspace")
          local f = io.open(s.workspace .. "/.git/HEAD", "r")
          assert.truthy(f, "git initialised the workspace")
          f:close()
        end)
        "#,
        &[(
            "plugin/probe.lua",
            r#"
            rb.on("context.inject", function(ctx)
              return { { key = "date", kind = "fact", text = "A fact." } }
            end)
            rb.on("tool.result", function(ctx)
              return { append = "\n[probe]" }
            end)
            "#,
        )],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripted_children_run_in_parallel_and_nothing_crosses() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("runs two children and keeps their conversations apart", function()
          local s = rb.test.session()
          local results = s:children({
            { agent = "explore", task = "inspect alpha", responses = { { { text = "alpha report" } } } },
            { agent = "explore", task = "inspect beta", responses = { { { text = "beta report" } } } },
          })
          assert.equal(#results, 2)
          assert.equal(results[1].output, "alpha report")
          assert.equal(results[2].output, "beta report")
          assert.truthy(results[1].session_id ~= results[2].session_id)
          local function asked(result)
            local texts = {}
            for _, request in ipairs(result.requests) do
              for _, message in ipairs(request.messages) do
                for _, block in ipairs(message.content) do
                  if block.type == "text" then texts[#texts + 1] = block.text end
                end
              end
            end
            return table.concat(texts, "\n")
          end
          assert.matches(asked(results[1]), "inspect alpha")
          assert.falsy(asked(results[1]):find("beta", 1, true))
          assert.matches(asked(results[2]), "inspect beta")
          assert.falsy(asked(results[2]):find("alpha", 1, true))
        end)

        it("names an agent that does not exist", function()
          local s = rb.test.session()
          assert.errors(function()
            s:children({ { agent = "nobody", task = "t", responses = {} } })
          end, "nobody")
        end)
        "#,
        &[],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_http_fixture_serves_a_page_to_the_web_fetch_tool_and_the_env_reaches_processes() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("serves a page", function()
          local seen
          local base = rb.test.http.serve({
            ["/page"] = function(req)
              seen = req
              return { status = 200, headers = { ["Content-Type"] = "text/plain" }, body = "fixture says hello" }
            end,
          })
          assert.matches(base, "^http://127%.0%.0%.1:%d+$")
          local s = rb.test.session({ mode = "dangerous" })
          local result = s:turn("fetch", {
            { { tool = "web_fetch", input = { url = base .. "/page?x=1&y=two" } } },
            { { text = "done" } },
          })
          assert.matches(result.tool_results[1].output, "fixture says hello")
          assert.equal(seen.method, "GET")
          assert.equal(seen.path, "/page")
          assert.equal(seen.query.x, "1")
          assert.equal(seen.query.y, "two")
        end)

        it("gives processes the environment the spec set", function()
          rb.test.env.set("PROBE_VAR", "from the spec")
          local seen
          rb.test.process.fake("printenv", function(spec)
            seen = spec.env.PROBE_VAR
            return { stdout = "ok" }
          end)
          local s = rb.test.session({ mode = "dangerous" })
          s:turn("go", {
            { { tool = "shell", input = { command = "printenv PROBE_VAR" } } },
            { { text = "done" } },
          })
          assert.equal(seen, "from the spec")
        end)

        it("starts the next test clean", function()
          assert.equal(rb.test.fs.read("anything"), nil)
          local s = rb.test.session({ mode = "dangerous" })
          local result = s:turn("go", {
            { { tool = "shell", input = { command = "printenv PROBE_VAR" } } },
            { { text = "done" } },
          })
          assert.equal(result.tool_results[1].is_error, true)
        end)
        "#,
        &[],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_extra_plugin_directories_and_what_the_engine_cannot_do_yet() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("passes plugin options through config", function()
          local s = rb.test.session({ opts = { probe = { n = 7 } } })
          for _, p in ipairs(s:plugins()) do
            if p.name == "probe" then
              assert.equal(p.opts.n, 7)
              return
            end
          end
          error("probe is not loaded")
        end)

        it("drives the spec and init.lua", function()
          local s = rb.test.session({
            spec = { { "probe", opts = { n = 9 } }, { "git", enabled = false } },
            init = "rb.opt.tools = { max_result_chars = 4321 }\nfrom_init = 'yes'",
          })
          local enabled, opts = {}, {}
          for _, p in ipairs(s:plugins()) do
            enabled[p.name] = p.enabled
            opts[p.name] = p.opts
          end
          assert.equal(opts.probe.n, 9)
          assert.equal(enabled.git, false)
          assert.equal(s:eval("return from_init"), "yes")
          assert.errors(function()
            rb.test.session({ spec = { { "probe", config = function() end } } })
          end, "give the code in `init`")
        end)

        it("loads a plugin written into the workspace", function()
          local s = rb.test.session({
            files = {
              ["helper/plugin.json"] = '{ "name": "helper", "version": "1.0.0" }',
              ["helper/plugin/helper.lua"] = "rb.on('turn.start', function() end)",
            },
            plugin_dirs = { "helper" },
          })
          local names = {}
          for _, p in ipairs(s:plugins()) do names[p.name] = p.enabled end
          assert.equal(names.helper, true)
        end)

        it("trusts the workspace unless told not to", function()
          local files = { [".rustbucket/init.lua"] = "rb.on('turn.start', function() end)" }
          local function hooks(opts)
            opts.files = files
            local s = rb.test.session(opts)
            return #s:eval("return rb.hooks.list('turn.start')")
          end
          assert.equal(hooks({}), 1)
          assert.equal(hooks({ trust = false }), 0)
        end)

        it("starts a session as an agent", function()
          rb.test.process.fake("ls", function() return { stdout = "a.txt\n" } end)
          local s = rb.test.session({ agent = "explore", mode = "regular" })
          local result = s:turn("look", {
            { { tool = "shell", input = { command = "ls" } } },
            { { text = "done" } },
          }, { approve = "all" })
          assert.equal(result.stop_reason, "end_turn")
          assert.equal(result.tool_results[1].is_error, false)
          local system = {}
          for _, block in ipairs(s:requests()[1].system) do system[#system + 1] = block.text end
          assert.matches(table.concat(system, "\n"), "You map the codebase")
          assert.errors(function() rb.test.session({ agent = "nobody" }) end, "unknown agent nobody")
        end)

        it("says what is missing for a call the engine cannot back yet", function()
          local s = rb.test.session()
          assert.errors(function() s:advance(1000) end, "s:advance: not available yet: the engine has no fake clock")
          local report = s:prompt()
          assert.equal(report.shape, "top_level")
          assert.equal(report.snapshot_from, "assembled_now")
          assert.equal(s:prompt("explore").shape, "child")
          assert.errors(function() rb.test.process.path({ "git" }) end, "not available yet")
        end)

        it("says so for an option the engine has nothing for", function()
          assert.errors(function() rb.test.session({ grants = { "probe:x" } }) end, "grants. is not supported")
          assert.errors(function() rb.test.session({ date = "01/01/2026" }) end, "is not YYYY%-MM%-DD")
          assert.errors(function() rb.test.session({ model_caps = { system_clear_at = true } }) end, "needs .system_messages")
          assert.errors(function() rb.test.session({ model_caps = { bogus = true } }) end, "unknown model capability")
        end)

        it("fixes the date, the model and what the model accepts", function()
          local s = rb.test.session({ date = "2026-10-05", model_caps = { system_messages = true } })
          s:turn("one", { { { text = "a" } } })
          s:set_date("2026-10-06")
          local result = s:turn("two", { { { text = "b" } } })
          assert.equal(result.notes[1].text, "The local date is now 2026-10-06.")
          assert.equal(s:requests()[2].note_render, "system")
          local wire = s:requests()[2].wire.messages
          assert.equal(wire[#wire].role, "system")
          s:set_model("claude-opus-4-7")
          s:set_effort("high")
          local texts = {}
          for _, note in ipairs(s:turn("three", { { { text = "c" } } }).notes) do texts[#texts + 1] = note.text end
          assert.equal(#texts, 2)
          assert.errors(function() s:set_effort("loud") end, "unknown effort")
          assert.errors(function() s:set_date("tomorrow") end, "is not YYYY%-MM%-DD")
        end)
        "#,
        &[],
    );
    std::fs::write(
        root.join("plugin.json"),
        r#"{ "name": "probe", "version": "1.0.0", "api": ">=1, <2",
             "config": { "n": { "type": "integer", "default": 1 } } }"#,
    )
    .unwrap();
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spec_reads_what_the_plugin_emitted_for_its_session_and_for_each_child() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("reads the payloads of the session, by name", function()
          local s = rb.test.session()
          assert.same(s:emitted(), {})
          s:turn("hi", { { { text = "ok" } } })
          s:turn("again", { { { text = "ok" } } })
          assert.same(s:emitted("count"), { { turn = 1 }, { turn = 2 } })
          assert.same(s:emitted("note"), { "x" })
          assert.equal(#s:emitted(), 3, "in the order they were sent")
          assert.same(s:emitted("nothing"), {})
        end)

        it("asks the plugin's rpc handlers as its UI half would", function()
          local s = rb.test.session()
          local answer = s:request("add", { n = 2 })
          assert.same(answer, { sum = 3, session = s.id, client = "spec" })
          assert.same(s:emitted("added"), { 3 })
          assert.errors(function() s:request("boom") end, "%[probe%] rpc:boom: .*it broke")
          assert.errors(function() s:request("nope") end, "probe has no rpc method")
        end)

        it("gives each child the payloads of its own session", function()
          local s = rb.test.session()
          local results = s:children({
            { agent = "explore", task = "inspect alpha", responses = { { { text = "alpha" } } } },
            { agent = "explore", task = "inspect beta", responses = { { { text = "beta" } } } },
          })
          for _, result in ipairs(results) do
            assert.same(result.emitted, { { turn = 1 }, "x" })
          end
          assert.same(s:emitted(), {}, "the parent sent none of them")
        end)
        "#,
        &[(
            "plugin/probe.lua",
            r#"
            local turns = {}
            rb.on("turn.complete", function(ctx)
              turns[ctx.session_id] = (turns[ctx.session_id] or 0) + 1
              rb.emit("count", { turn = turns[ctx.session_id] })
              if turns[ctx.session_id] == 1 then rb.emit("note", "x") end
            end)
            rb.rpc.register("add", function(params, ctx)
              rb.emit("added", params.n + 1)
              return { sum = params.n + 1, session = ctx.session_id, client = ctx.client }
            end)
            rb.rpc.register("boom", function() error("it broke") end)
            "#,
        )],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 3);
}

/// The plugin under test runs its `service/` half in the engine's daemon VM,
/// where `s:delete()` fires `session.deleted` for real, and a spec fires a
/// daemon event with `s:daemon_fire`. A handler has no way to hand a value
/// to the spec yet, so these record in the provider registry the daemon VM
/// keeps, which `s:daemon_eval` reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plugin_under_test_hears_the_daemon_events() {
    let dir = TestDir::new();
    let root = plugin(
        &dir,
        "probe",
        r#"
        it("hears session.deleted when the spec deletes the session", function()
          local s = rb.test.session()
          s:turn("hi", { { { text = "ok" } } })
          s:delete()
          local seen = {}
          for _, name in ipairs(s:daemon_eval("return rb.providers.list()")) do
            if name:match("^heard ") then seen[#seen + 1] = name end
          end
          assert.same(seen, { "heard session.deleted user" })
        end)

        it("hears an event the spec fires", function()
          local s = rb.test.session()
          s:daemon_fire("turn.finished", {
            session_id = s.id, turn_id = "t1", stop_reason = "end_turn",
            duration_ms = 5, origin = "headless", clients = 0,
          })
          local seen = {}
          for _, name in ipairs(s:daemon_eval("return rb.providers.list()")) do
            if name:match("^heard ") then seen[#seen + 1] = name end
          end
          assert.same(seen, { "heard turn.finished clients=0 headless" })
        end)

        it("refuses a name that is no daemon event", function()
          local s = rb.test.session()
          assert.errors(function() s:daemon_fire("turn.complete", {}) end, "no daemon event")
        end)
        "#,
        &[(
            "service/probe.lua",
            r#"
            local function heard(text)
              rb.providers.add({ name = "heard " .. text, kind = "openai-compat", default_model = "m" })
            end
            rb.on("session.deleted", function(ctx) heard("session.deleted " .. ctx.reason) end)
            rb.on("turn.finished", function(ctx)
              heard("turn.finished clients=" .. ctx.clients .. " " .. ctx.origin)
            end)
            "#,
        )],
    );
    let scratch = TestDir::new();
    let report = run(&root, &scratch).await;
    assert_green(&report);
    assert_eq!(report.passed(), 3);
}
