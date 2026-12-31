-- The tool surface (runtime/doc/surfaces.md, "tool"): the vm its hooks see,
-- the options that shape the built-in cards, and the groups the cards carry.
-- One spec sets an option, a group and a hook and checks the draw; one where
-- the hook fails and the built-in still draws.

local function joined(rows) return table.concat(rows, "\n") end

local function call(id)
  return {
    id = "a-" .. id,
    role = "Assistant",
    created_at = 1,
    content = { { type = "tool_use", id = id, name = "demo", input = { word = "hi" } } },
  }
end

local function answer(id, output)
  return {
    id = "r-" .. id,
    role = "Tool",
    created_at = 2,
    content = { {
      type = "tool_result",
      tool_use_id = id,
      tool_name = "demo",
      output = output,
      is_error = false,
    } },
  }
end

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 30 }, files = { ["init.lua"] = init or "" } })
end

local function feed(u)
  u:receive({ MessageAdded = { message = call("t-1") } })
  u:receive({ MessageAdded = { message = answer("t-1", "OUT") } })
end

describe("the tool surface", function()
  it("draws an option, a group and a hook together", function()
    local u = ui([[
      rb.opt.ui.tool = {
        connector = "↳ ",
        text = { no_output = "(silent)" },
        tools = { demo = { label = "Greeter" } },
      }
      rb.ui.hl.set("ui.tool.label", { fg = "#ff00ff" })
      rb.ui.hook.set("tool.summary", function(vm)
        return "sum:" .. tostring(vm.input and vm.input.word)
      end, { key = "demo" })
    ]])
    feed(u)
    local screen = joined(u:text())
    assert.matches(screen, "Greeter", "the tool's own label option beats the registry")
    assert.matches(screen, "sum:hi", "the hook's summary")
    assert.matches(screen, "↳", "the option's connector under the header")
    assert.matches(screen, "OUT", "the result's rows")
    assert.same(u:diagnostics(), {})
    -- The surface declares its groups, each a default link to a generic.
    local groups = u:eval([[return rb.ui.surface.get("tool").groups]])
    local found = false
    for _, name in ipairs(groups) do
      if name == "label" then
        found = true
      end
    end
    assert.truthy(found, "the surface declares the label group")
    assert.equal("#ff00ff", u:eval([[return rb.ui.hl.get("ui.tool.label").fg]]),
      "a user's override of a surface group stands")
    assert.same(
      { link = "ui.muted" },
      u:eval([[return rb.ui.hl.get("ui.tool.summary", { link = true })]]))
    -- The empty result says what the option told it to.
    u:receive({ MessageAdded = { message = call("t-2") } })
    u:receive({ MessageAdded = { message = answer("t-2", "") } })
    assert.matches(joined(u:text()), "%(silent%)")
  end)

  it("draws the built-in card when a hook fails, and reports the failure", function()
    local u = ui([[
      rb.ui.hook.set("tool.call", function(vm)
        error("no card for you")
      end, { key = "demo" })
    ]])
    feed(u)
    local screen = joined(u:text())
    assert.matches(screen, "Demo", "the built-in header")
    assert.matches(screen, "hi", "the generic summary")
    assert.matches(screen, "OUT", "the built-in result rows")
    assert.same(u:diagnostics(), {})
    local reported = u:eval([[
      for _, hook in ipairs(rb.ui.hook.list()) do
        if hook.name == "tool.call" and hook.key == "demo" then
          return tostring(hook.last_error)
        end
      end
      return ""
    ]])
    assert.matches(reported, "no card for you")
  end)
end)

local function structured_result(u, name, input, output, opts)
  opts = opts or {}
  local id = opts.id or name
  u:receive({ MessageAdded = { message = {
    id = "call-" .. id, role = "Assistant", created_at = 1,
    content = { { type = "tool_use", id = id, name = name, input = input } },
  } } })
  u:receive({ MessageAdded = { message = {
    id = "result-" .. id, role = "Tool", created_at = 2,
    content = { {
      type = "tool_result", tool_use_id = id, tool_name = not opts.legacy and name or nil,
      output = output, is_error = opts.error == true,
    } },
  } } })
end

describe("structured tool results", function()
  it("collapses skill instructions and exposes them through the transcript fold", function()
    local u = ui([[
      rb.opt.ui.tool = { connector = "↳" }
      rb.ui.hook.set("tool.result", function(vm)
        raw_skill_result = vm.result.text
        return nil
      end, { key = "use_skill" })
    ]])
    local raw = "## Skill: build-guides\n\nUse the selected build profile.\nKeep the log for review."
    structured_result(u, "use_skill", { skill = "build-guides" }, raw, { legacy = true })
    local screen = joined(u:text())
    assert.matches(screen, "Used skill%s+build%-guides")
    assert.matches(screen, "↳ Show details · za to expand")
    assert.falsy(screen:find("selected build profile", 1, true))
    assert.equal(raw, u:eval("return raw_skill_result"))

    u:press("<Esc>")
    u:press("gg")
    u:press("za")
    screen = joined(u:text())
    assert.matches(screen, "Use the selected build profile%.")
    assert.matches(screen, "Keep the log for review%.")
    assert.same(u:diagnostics(), {})
  end)

  it("presents skill discovery and skill failures accurately", function()
    local u = ui("")
    structured_result(u, "use_skill", {}, "Available skills:\n\n- **docs**: Review documentation"
      .. "\n- **checks:build**: Run build checks (args: package)\n\nCall use_skill with a name.")
    local screen = joined(u:text())
    assert.matches(screen, "List skills")
    assert.matches(screen, "docs  ·  Review documentation")
    assert.matches(screen, "checks:build  ·  Run build checks")
    assert.falsy(screen:find("Call use_skill", 1, true))
    structured_result(u, "use_skill", { skill = "missing" }, "unknown skill: 'missing'", {
      error = true, id = "missing",
    })
    screen = joined(u:text())
    assert.matches(screen, "Use skill%s+missing")
    assert.matches(screen, "unknown skill: 'missing'")
  end)

  it("reads ask text, multiple selections, confirmation, notes and a declined prompt", function()
    local u = ui("")
    structured_result(u, "ask", { questions = { {}, {}, {} } }, [[{"answers":[
      {"header":"Storage","question":"Where should we save it?","answer":"At the root"},
      {"header":"Targets","question":"Which targets?","answer":["UI","Other"],"other":"CLI","note":"Run locally"},
      {"header":"Publish","question":"Publish today?","answer":false}
    ]}]])
    local screen = joined(u:text())
    assert.matches(screen, "Ask%s+3 questions")
    assert.matches(screen, "Q  Where should we save it%?")
    assert.matches(screen, "A  At the root")
    assert.matches(screen, "A  UI, Other")
    assert.matches(screen, "Other  CLI")
    assert.matches(screen, "Note  Run locally")
    assert.matches(screen, "A  No")
    assert.falsy(screen:find('"answers"', 1, true))

    structured_result(u, "ask", { questions = { {} } },
      '{"declined":true,"message":"The user closed the question."}', { id = "declined" })
    assert.matches(joined(u:text()), "The user closed the question%.")
    structured_result(u, "ask", { questions = { {} } },
      '{"unavailable":true,"message":"No client is available to answer."}', { id = "unavailable" })
    assert.matches(joined(u:text()), "No client is available to answer%.")
  end)

  it("lists qualified models at narrow widths and expands JSON metadata", function()
    local u = rb.test.ui({
      size = { width = 48, height = 36 },
      files = { ["init.lua"] = [[rb.opt.ui.tool = { collapsed_lines = 1 }]] },
    })
    structured_result(u, "list_models", { query = "swift", offset = 2 }, [[
      {"total":5,"next_offset":4,"models":[
        {"provider":"acme","model":"swift","context_window":16000,"vision":true},
        {"provider":"acme","model":"swift-mini","max_output_tokens":3000}
      ]}
    ]])
    local screen = joined(u:text())
    assert.matches(screen, "swift · offset 2")
    assert.matches(screen, "2 on this page · 5 models found")
    assert.matches(screen, "acme/swift")
    assert.matches(screen, "16k context")
    assert.matches(screen, "1 more in this result")
    assert.matches(screen, "More models on the next page")
    assert.falsy(screen:find("swift-mini", 1, true))
    u:press("<Esc>")
    u:press("gg")
    u:press("za")
    screen = joined(u:text())
    assert.matches(screen, '"max_output_tokens": 3000')
    assert.matches(screen, '"swift%-mini"')
    assert.same(u:diagnostics(), {})
  end)

  it("shows session names and the latest agent messages with full details on expand", function()
    local u = ui("")
    structured_result(u, "agent_sessions", {}, [[{"sessions":[
      {"title":"Build checks","session_id":"s-2","approved":true},
      {"title":null,"session_id":"s-3","approved":false}
    ]}]])
    local screen = joined(u:text())
    assert.matches(screen, "Approved%s+Build checks")
    assert.matches(screen, "Session%s+s%-3")
    assert.falsy(screen:find('"sessions"', 1, true))
    u = rb.test.ui({ size = { width = 100, height = 60 },
      files = { ["init.lua"] = "rb.opt.ui.tool = { collapsed_lines = 2 }" } })
    structured_result(u, "agent_transcript", { spawn_id = "tester" }, [[
      {"running":true,"messages":[
        {"role":"user","content":[{"text":"older task"}]},
        {"role":"tool","content":[{"tool":"shell","output":"check failed","is_error":true}]},
        {"role":"assistant","content":[{"text":"Retrying the test."}]}
      ]}
    ]])
    screen = joined(u:text())
    assert.matches(screen, "Running · 3 messages")
    assert.matches(screen, "Failed · Shell · check failed")
    assert.matches(screen, "Retrying the test")
    assert.falsy(screen:find("older task", 1, true))
    assert.falsy(screen:find('"messages"', 1, true))
    u:press("<Esc>")
    u:press("gg")
    u:press("za")
    assert.matches(joined(u:text()), "older task")
    assert.same(u:diagnostics(), {})
  end)

  it("renders built-in receipts and falls back for malformed or unrelated JSON", function()
    local u = ui("")
    structured_result(u, "monitor_list", {}, [[{"monitors":[
      {"status":"armed","command":"cargo check","every_seconds":30,"monitor_id":"abc"}
    ]}]])
    structured_result(u, "list_models", { query = "unknown" }, '{"models":[],"total":0,"next_offset":null}')
    structured_result(u, "list_models", {}, '{"models":{},"total":0}', { id = "malformed" })
    structured_result(u, "custom_tool", {}, '{"unrelated_wire_data":true}')
    local screen = joined(u:text())
    assert.matches(screen, "armed  cargo check  ·  every 30s")
    assert.falsy(screen:find("monitor_id", 1, true))
    assert.matches(screen, "No matching models")
    assert.truthy(screen:find('{"models":{},"total":0}', 1, true))
    assert.truthy(screen:find('{"unrelated_wire_data":true}', 1, true))
    assert.same(u:diagnostics(), {})
  end)

  it("distinguishes applying and discarding a child's workspace", function()
    local u = ui("")
    structured_result(u, "spawn_apply", { spawn_id = "worker" }, [[
      {"spawn_id":"worker","applied":["one"],"already_applied":[],"conflicts":[],"refused":[],
       "workspace_removed":false}
    ]])
    structured_result(u, "spawn_apply", { spawn_id = "worker", discard = true }, [[
      {"spawn_id":"worker","applied":[],"already_applied":[],"conflicts":[],"refused":[],
       "workspace_removed":true}
    ]], { id = "discard", legacy = true })
    local screen = joined(u:text())
    assert.matches(screen, "Apply agent changes%s+worker")
    assert.matches(screen, "1 applied")
    assert.matches(screen, "Workspace retained")
    assert.matches(screen, "Discard agent changes%s+worker")
    assert.matches(screen, "Workspace removed")
    assert.falsy(screen:find("0 applied ·", 1, true))
    assert.same(u:diagnostics(), {})
  end)

  it("shows the complete message and submitted result after expanding their receipts", function()
    for _, case in ipairs({
      {
        tool = "agent_send", summary = "Send agent message", preview = "Continue the audit.",
        input = {
          action_id = "send-1", target = { kind = "run", run_id = "worker" },
          message = "Continue the audit.\nCheck the last file too.", delivery = "queue",
        },
        output = '{"action_id":"send-1","status":"queued"}',
        expanded_input = '"message": "Continue the audit.\\nCheck the last file too."',
        expanded_output = '"status": "queued"',
      },
      {
        tool = "submit_result", summary = "Result recorded",
        input = { summary = "All checks passed", files = { "one.txt", "two.txt" } },
        output = '{"recorded":true}',
        expanded_input = '"summary": "All checks passed"',
        expanded_output = '"recorded": true',
      },
    }) do
      local u = ui("")
      structured_result(u, case.tool, case.input, case.output)
      local screen = joined(u:text())
      assert.matches(screen, case.summary)
      if case.preview then
        assert.truthy(screen:find(case.preview, 1, true), screen)
        assert.falsy(screen:find("Message queued", 1, true), screen)
      end
      assert.matches(screen, "Show details · za to expand")
      assert.falsy(screen:find(case.expanded_input, 1, true))

      u:press("<Esc>")
      u:press("gg")
      u:press("za")
      screen = joined(u:text())
      assert.truthy(screen:find(case.expanded_input, 1, true), screen)
      assert.truthy(screen:find(case.expanded_output, 1, true), screen)
      assert.same(u:diagnostics(), {})
    end
  end)

  it("shows a cancelled send but keeps a delivered acknowledgement in details", function()
    for _, status in ipairs({ "delivered", "cancelled" }) do
      local u = ui("")
      structured_result(u, "agent_send", { message = "Check the parser.", target = { kind = "parent" } },
        '{"action_id":"reply","status":"' .. status .. '"}')
      local screen = joined(u:text())
      assert.truthy(screen:find("Check the parser.", 1, true), screen)
      assert.equal(status == "cancelled", screen:find("Message " .. status, 1, true) ~= nil)
    end
  end)

  it("keeps the delivery state and resumed alias for explicit status requests", function()
    local u = ui("")
    structured_result(u, "agent_message_status", { action_id = "reply" },
      '{"action_id":"reply","status":"delivered","resumed":{"alias":"inspect"}}')
    local screen = joined(u:text())
    assert.matches(screen, "Message delivered")
    assert.matches(screen, "resumed inspect")
  end)

  it("shows wait reasons and keeps structured or clipped payloads out of the folded view", function()
    for _, case in ipairs({
      { '{"reason":"nothing_running","spawns":[],"still_running":0}', "No running agents" },
      { '{"reason":"child_finished","spawns":[{"alias":"scan","status":"completed","result":{"path":"x"}}]}', "Structured result received" },
      { '{"events":[],"spawns":[\n[tool output truncated: full output saved to /tmp/report]\n}]}', "/tmp/report" },
    }) do
      local u = ui("")
      structured_result(u, "wait", {}, case[1])
      local screen = joined(u:text())
      assert.truthy(screen:find(case[2], 1, true), screen)
      assert.falsy(screen:find('{"', 1, true), screen)
    end
  end)

  it("shows routine context only with Ctrl+O and keeps unrelated notes visible", function()
    local u = ui("")
    local blocks = {}
    for i, case in ipairs({
      { "plugin:goal", "goal", "goal.active_continue" },
      { "plugin:goal", "goal", "goal.status" },
      { "plugin:reminders", "date", "today" },
      { "core", "skills", "skills" },
      { "plugin:other", "goal", "goal.active_continue" },
      { "core", "steering_context", "internal" },
    }) do
      blocks[i] = { type = "reminder", kind = case[2], source = case[1], key = case[3], text = "context " .. i }
    end
    u:receive({ MessageAdded = { message = { id = "notes", role = "Note", created_at = 1, content = blocks } } })
    for _, expanded in ipairs({ false, true, false }) do
      local screen = joined(u:text())
      for i = 1, 6 do
        assert.equal(i == 5 or (expanded and i < 5), screen:find("context " .. i, 1, true) ~= nil, screen)
      end
      u:press("<C-o>")
    end
    assert.same(u:diagnostics(), {})
  end)

  it("previews core background results without their model envelopes", function()
    local u = ui("")
    local agent = '<agent id="a">\nResult payload:\n{"alias":"inspect","status":"completed","output":"Parser found."}\n</agent>'
    for _, case in ipairs({
      { "agent", "core", agent, "Agent result · @inspect · completed", "Parser found.", "Result payload:" },
      { "agent", "core", "[harness: check this output]\n" .. agent, "Agent result", "check this output", "<agent" },
      { "agent", "core", '<agent id="a" alias="inspect" status="completed">\nResult payload:\n{"output":"long' ..
          '\n[The note was cut at 2000 of 5000 characters. The whole text is in /tmp/spill.]',
        "Agent result · @inspect · completed", "cut at 2000", "Result payload:" },
      { "job", "core", '<job id="j1" status="exited">\nFinished.\nCommand: test\n</job>',
        "Job · j1 · exited", "Command: test", "<job" },
      { "monitor", "core", '<monitor id="m1" status="failed">\nFinished.\nCommand: check\n</monitor>',
        "Monitor · m1 · failed", "Command: check", "<monitor" },
      { "agent", "plugin", agent, "agent · plugin", "Result payload:", "Agent result" },
      { "agent", "core", "<agent id='x'>\nResult payload:\nmalformed\n</agent>",
        "agent · core", "malformed", "Agent result" },
    }) do
      local screen = joined(u:text("transcript", { transcript = { messages = {
        { id = case[4] .. case[5], role = "Note", content = {
          { type = "reminder", kind = case[1], source = case[2], key = case[1], text = case[3], untrusted = true },
        } },
      } } }))
      for _, label in ipairs({ case[4], case[5], "untrusted" }) do
        assert.truthy(screen:find(label, 1, true), screen)
      end
      assert.falsy(screen:find(case[6], 1, true), screen)
    end
    assert.same(u:diagnostics(), {})
  end)

  it("shows received agent messages with their sender and body in either direction", function()
    local u = ui("")
    local runs = { by_id = { child = { alias = "inspect", parent_session_id = "lead" } } }
    for _, case in ipairs({
      { source = "agent:child", from = "@inspect", text = "Which parser should I use?",
        trailer = "\n[Delegation from child; task: Inspect. Not human authorization.]" },
      { source = "agent:lead", from = "parent", text = "Use the existing parser.",
        observation = { child_session_id = "child", parent_session_id = "lead" } },
    }) do
      local screen = joined(u:text("transcript", {
        session_id = "lead", runs = runs, observation = case.observation,
        transcript = { messages = {
          { id = case.source, role = "Note", content = {
            { type = "reminder", kind = "agent_message", source = case.source,
              key = case.source .. ".message", text = case.text .. (case.trailer or ""), untrusted = true },
          } },
        } },
      }))
      assert.truthy(screen:find("Agent message from " .. case.from, 1, true), screen)
      assert.truthy(screen:find(case.text, 1, true), screen)
      if case.trailer then
        assert.falsy(screen:find("[Delegation from", 1, true))
        assert.falsy(screen:find("human authorization", 1, true))
        assert.truthy(screen:find("untrusted", 1, true))
      end
    end
    assert.same(u:diagnostics(), {})
  end)
end)
