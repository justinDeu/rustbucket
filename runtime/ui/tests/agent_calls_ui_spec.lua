local function joined(u, state) return table.concat(u:text("transcript", state), "\n") end
local function call(id, name)
  return { type = "tool_use", id = id, name = name or "spawn", input = { title = "Inspect " .. id, task = "Inspect code", agent = "explore" } }
end
local function msg(id, role, content) return { id = id, role = role, content = content, created_at = 1 } end
local function result(id, output, err)
  return { type = "tool_result", tool_use_id = id, tool_name = "spawn", output = output, is_error = err or false }
end
local function ui(option)
  return rb.test.ui({ size = { width = 120, height = 80 }, files = {
    ["init.lua"] = 'rb.opt.ui.' .. (option or "group_agent_calls") .. ' = true',
  } })
end
local function add(u, m) u:receive({ MessageAdded = { message = m } }) end

describe("synchronous agent call groups", function()
  it("preserves results and attribution while hiding a synchronous card's start notice", function()
    local u = ui()
    add(u, msg("a", "Assistant", { call("a"), call("b"), call("c") }))
    assert.matches(joined(u), "3 agent calls")
    u:receive({ ChildSpawned = { parent_session_id = "p", child_session_id = "run-a",
      agent = "explore", focus = "DUPLICATE", parent_tool_use_id = "a" } })
    assert.falsy(joined(u):find("DUPLICATE started", 1, true))
    local a = result("a", '{"spawn_id":"run-a","alias":"inspect-a","status":"completed","is_error":false,"elapsed_seconds":2,"output":"RESULT-A"}')
    a.modified_by = { "review-hook" }
    a.display = { auto_approval = { reviewer = "reviewer" } }
    add(u, msg("r", "Tool", { result("c", "RESULT-C"), result("b", "RESULT-B"), a }))
    local text = joined(u)
    assert.matches(text, "3 agent calls completed")
    assert.matches(text, "├ Inspect a")
    assert.matches(text, "└ Inspect c")
    assert.falsy(text:find("├ ●", 1, true))
    assert.matches(text, "RESULT%-B")
    assert.matches(text, "RESULT%-C")
    assert.matches(text, "inspect%-a")
    assert.matches(text, "RESULT%-A")
    assert.falsy(text:find("DUPLICATE started", 1, true))
    assert.matches(text, "changed by review%-hook")
    assert.matches(text, "Auto%-classifier approved")
    assert.matches(text, "reviewer")
    assert.falsy(text:find("background agents", 1, true))
    assert.falsy(text:find("launched", 1, true))
  end)

  it("retains failures and invalidates replacement results", function()
    local u = ui()
    local state = { transcript = { messages = {
      msg("a", "Assistant", { call("a"), call("b") }),
      msg("r", "Tool", { result("a", "SUCCESS"), result("b", "SUCCESS") }),
    } } }
    assert.matches(joined(u, state), "2 agent calls completed")
    for _, reason in ipairs({ "DENIED", "CANCELLED", "FAILED" }) do
      state.transcript.messages[2].content[2] = result("b", reason, true)
      local text = joined(u, state)
      assert.matches(text, "1 completed, 0 pending, 1 failed")
      assert.matches(text, reason)
    end
  end)

  it("summarizes foreground completions and background launches in either order", function()
    for _, background_first in ipairs({ false, true }) do
      local u = ui()
      local foreground, background = call("foreground"), call("background")
      foreground.input.background = false
      background.input.background = true
      add(u, msg("a", "Assistant", background_first and { background, foreground } or { foreground, background }))
      add(u, msg("r", "Tool", {
        result("background", '{"spawn_id":"run-bg","alias":"worker","status":"running","extra":"BACKGROUND-DETAIL"}'),
        result("foreground", '{"spawn_id":"run-fg","status":"completed","output":"FOREGROUND-RESULT"}'),
      }))
      local text = joined(u)
      assert.matches(text, "2 agent calls · 1 completed, 1 launched")
      assert.matches(text, "Inspect background · launched")
      assert.matches(text, "FOREGROUND%-RESULT")
      assert.falsy(text:find("BACKGROUND-DETAIL", 1, true))
      u:press("<Esc>")
      u:text()
      if background_first then u:press("k") end
      u:press("o")
      text = joined(u)
      assert.matches(text, "BACKGROUND%-DETAIL")
      assert.matches(text, "FOREGROUND%-RESULT")
    end
  end)

  it("keeps streaming partial inputs pending without background claims", function()
    local u = ui()
    local text = joined(u, { transcript = { messages = {}, streaming = { tool_uses = {
      { id = "a", name = "spawn", input = '{"task":' },
      { id = "b", name = "spawn", input = '{' },
    } } } })
    assert.matches(text, "2 agent calls")
    for _, word in ipairs({ "completed", "launched", "launching", "background" }) do
      assert.falsy(text:find(word, 1, true))
    end
  end)

  it("does not cross separate messages, prose or unrelated tools", function()
    local u = ui()
    add(u, msg("a", "Assistant", { call("a") }))
    add(u, msg("b", "Assistant", { call("b"), { type = "text", text = "BETWEEN" }, call("c"),
      call("shell", "shell"), call("d"), call("read", "read_file"), call("e") }))
    assert.falsy(joined(u):find("agent calls", 1, true))
  end)

  it("groups under either option, and a background call renders as a launch tree", function()
    local old = ui("group_background_agents")
    add(old, msg("a", "Assistant", { call("a"), call("b") }))
    assert.matches(joined(old), "2 agent calls")
    local u = ui()
    local background = function(id)
      return { type = "tool_use", id = id, name = "spawn",
        input = { background = true, title = "Inspect " .. id, task = "Inspect code", agent = "explore" } }
    end
    add(u, msg("a", "Assistant", { background("a"), background("b") }))
    assert.matches(joined(u), "2 background agents launching")
  end)
end)
