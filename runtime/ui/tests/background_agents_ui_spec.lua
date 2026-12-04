local function joined(rows) return table.concat(rows, "\n") end
local function call(id)
  return { type = "tool_use", id = id, name = "spawn", input = { background = true, title = "Inspect " .. id, task = "Inspect code", agent = "explore" } }
end
local function msg(id, role, content)
  return { id = id, role = role, content = content, created_at = 1 }
end
local function result(id, output, error)
  return { type = "tool_result", tool_use_id = id, tool_name = "spawn", output = output, is_error = error or false }
end
local function success(id)
  return result(id, '{"spawn_id":"run-' .. id .. '","alias":"inspect-' .. id .. '","status":"running","extra":"DETAIL-' .. id .. '"}')
end
local function ui(width)
  return rb.test.ui({ size = { width = width or 120, height = 60 },
    files = { ["init.lua"] = 'rb.opt.ui.group_background_agents = true' } })
end
local function add(u, m) u:receive({ MessageAdded = { message = m } }) end

describe("background agent launch groups", function()
  it("is opt-in", function()
    local u = rb.test.ui()
    add(u, msg("assistant", "Assistant", { call("a"), call("b") }))
    assert.falsy(joined(u:text()):find("background agents", 1, true))
  end)

  it("updates pending groups with reversed results and preserves per-call folds and metadata", function()
    local u = ui()
    add(u, msg("assistant", "Assistant", { call("a"), call("b") }))
    assert.matches(joined(u:text()), "2 background agents launching")
    local a = success("a")
    a.modified_by = { "review-hook" }
    a.display = { auto_approval = { reviewer = "reviewer" } }
    add(u, msg("r", "Tool", { success("b"), a }))
    local text = joined(u:text())
    assert.matches(text, "2 background agents launched")
    assert.matches(text, "├ Inspect a")
    assert.matches(text, "└ Inspect b")
    assert.falsy(text:find("├ ●", 1, true))
    assert.matches(text, "changed by review%-hook")
    assert.matches(text, "Auto%-classifier")
    assert.matches(text, "approved ·")
    assert.matches(text, "reviewer")
    assert.falsy(text:find("DETAIL", 1, true))
    u:press("<Esc>")
    u:text()
    u:press("o")
    u:text()
    u:press("k")
    u:press("o")
    text = joined(u:text())
    assert.matches(text, "DETAIL%-a")
    assert.matches(text, "DETAIL%-b")
    assert.truthy(text:find("Inspect a", 1, true) < text:find("DETAIL-a", 1, true))
    assert.truthy(text:find("DETAIL-a", 1, true) < text:find("Inspect b", 1, true))
    u:press("o")
    u:press("j")
    u:press("o")
    assert.falsy(joined(u:text()):find("DETAIL", 1, true))
  end)

  it("keeps failures, denials, cancellation, malformed and orphan results visible", function()
    for _, output in ipairs({ "DENIED", "CANCELLED", "malformed", '{"spawn_id":"odd"}', '{"spawn_id":"odd","status":"failed"}' }) do
      local u = ui()
      add(u, msg("assistant", "Assistant", { call("a"), call("b") }))
      add(u, msg("r", "Tool", { result("b", output, output == "DENIED" or output == "CANCELLED"), success("a") }))
      local text = joined(u:text())
      assert.matches(text, "1 launched, 0 launching, 1 unconfirmed")
      assert.truthy(text:find(output, 1, true), text)
    end
    local u = ui()
    add(u, msg("r", "Tool", { result("orphan", "ORPHAN") }))
    assert.matches(joined(u:text()), "ORPHAN")
  end)

  it("does not group across prose, unrelated calls, or message boundaries", function()
    local u = ui()
    add(u, msg("assistant", "Assistant", { call("a"), { type = "text", text = "BETWEEN" }, call("b"),
      { type = "tool_use", id = "shell", name = "shell", input = { command = "echo OTHER" } }, call("c") }))
    add(u, msg("b", "Assistant", { call("d") }))
    local text = joined(u:text())
    assert.falsy(text:find("background agents", 1, true))
    assert.truthy(text:find("Inspect a", 1, true) < text:find("BETWEEN", 1, true))
    assert.truthy(text:find("BETWEEN", 1, true) < text:find("Inspect b", 1, true))
    assert.truthy(text:find("Inspect b", 1, true) < text:find("OTHER", 1, true))
  end)

  it("invalidates a grouped result changed under the same message id", function()
    local u = ui()
    local state = { transcript = { messages = {
      msg("assistant", "Assistant", { call("a"), call("b") }),
      msg("results", "Tool", { success("a"), success("b") }),
    } } }
    assert.matches(joined(u:text("transcript", state)), "2 background agents launched")
    state.transcript.messages[2].content[2] = result("b", "REPLACED_DENIAL", true)
    local text = joined(u:text("transcript", state))
    assert.matches(text, "1 launched, 0 launching, 1 unconfirmed")
    assert.matches(text, "REPLACED_DENIAL")
  end)

  it("hides only identified grouped successes in either event order, warm or cold", function()
    for _, starts_first in ipairs({ true, false }) do
      for _, warm in ipairs({ true, false }) do
        local u = ui()
        add(u, msg("assistant", "Assistant", { call("a"), call("b") }))
        local function starts()
          for _, id in ipairs({ "a", "b", "external" }) do
            u:receive({ ChildSpawned = { parent_session_id = "p", child_session_id = "run-" .. id,
              agent = "explore", focus = "SAME TITLE" } })
          end
          add(u, msg("unrelated", "System", { { type = "text", text = "→ SAME TITLE started" } }))
        end
        local function results() add(u, msg("r", "Tool", { success("b"), success("a") })) end
        if starts_first then starts() else results() end
        if warm then u:text() end
        if starts_first then results() else starts() end
        local text = joined(u:text())
        local _, count = text:gsub("SAME TITLE started", "")
        assert.equal(2, count) -- external and ordinary system message, despite identical titles
        assert.equal(text, joined(u:text()))
        u:receive({ ChildFinished = { parent_session_id = "p", child_session_id = "run-a",
          agent = "explore", focus = "FINISH", is_error = true } })
        assert.matches(joined(u:text()), "FINISH")
      end
    end
  end)

  it("invalidates notice identity alone and never reuses hidden navigation rows", function()
    local u = ui()
    local state = { transcript = { messages = {
      msg("assistant", "Assistant", { call("a"), call("b") }),
      msg("notice", "System", { { type = "text", text = "NOTICE" } }),
      msg("results", "Tool", { success("a"), success("b") }),
    } } }
    local visible = joined(u:text("transcript", state))
    assert.matches(visible, "NOTICE")
    state.transcript.child_start_notices = { notice = "run-a" }
    local hidden = joined(u:text("transcript", state))
    assert.falsy(hidden:find("NOTICE", 1, true))
    assert.equal(hidden, joined(u:text("transcript", state)))
    state.transcript.child_start_notices = {}
    assert.equal(visible, joined(u:text("transcript", state)))
  end)

  it("preserves starts for opt-off, singletons, pending, errors, malformed and orphan results", function()
    for _, scenario in ipairs({ "off", "singleton", "pending", "error", "malformed", "orphan" }) do
      local u = scenario == "off" and rb.test.ui() or ui()
      if scenario ~= "orphan" then
        add(u, msg("assistant", "Assistant", scenario == "singleton" and { call("a") } or { call("a"), call("b") }))
      end
      u:receive({ ChildSpawned = { parent_session_id = "p", child_session_id = "run-a",
        agent = "explore", focus = "KEEP" } })
      u:text()
      if scenario ~= "pending" then
        local r = success("a")
        if scenario == "error" then r.is_error = true end
        if scenario == "malformed" then r.output = "not JSON" end
        add(u, msg("r", "Tool", { r }))
      end
      assert.matches(joined(u:text()), "KEEP started")
    end
  end)

  it("renders narrow groups and streaming partial inputs without claiming success", function()
    for _, width in ipairs({ 3, 18, 120 }) do
      local u = ui(width)
      local text = joined(u:text("transcript", { transcript = {
        messages = {}, streaming = { tool_uses = {
          { id = "a", name = "spawn", input = '{"background":true,"task":' },
          { id = "b", name = "spawn", input = '{"background":true' },
        } },
      } }))
      if width == 120 then
        assert.matches(text, "2 background agents launching")
        assert.falsy(text:find("launched", 1, true))
      end
    end
  end)
end)
