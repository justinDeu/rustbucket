-- The recipes of "Customizing the status line" (runtime/doc/ui.md), run as
-- written, and what the line holds: steady state, not events.

local function status(fields)
  local snapshot = {
    provider = "anthropic",
    model = "claude-sonnet-5",
    mode = "regular",
    context = { used = 84120, window = 200000, percent = 42 },
    queued_inputs = 0,
    running_jobs = 0,
    running_agents = 0,
  }
  for key, value in pairs(fields or {}) do
    snapshot[key] = value
  end
  return { StatusChanged = { status = snapshot } }
end

local function ui(init)
  local u = rb.test.ui({
    size = { width = 200, height = 24 },
    files = { ["init.lua"] = init or "" },
  })
  u:receive(status())
  return u
end

describe("changing one segment", function()
  it("replaces the context text through a hook on its id", function()
    local u = ui([[
      rb.ui.hook.set("statusline.segment", function(state)
        local context = state.status and state.status.context
        if not context or not context.percent then
          return nil
        end
        return { text = "ctx " .. math.floor(context.percent) .. "%", style = "body.dim" }
      end, { key = "context" })
    ]])
    local line = u:statusline()
    assert.matches(line, "ctx 42%%")
    assert.falsy(line:find("84.1k", 1, true), "the built-in's figures are gone")
    assert.matches(line, "config", "the other segments still draw")
  end)

  it("edits the text of the built-in node, parts included", function()
    local u = ui([[
      rb.ui.hook.set("statusline.segment", function(state, ctx)
        local seg = ctx.default()
        if seg then
          seg.text = (seg.text:gsub("^ctx ", ""))
        end
        return seg
      end, { key = "context" })
    ]])
    local line = u:statusline()
    assert.matches(line, "84.1k/200k %(42%%%)")
    assert.falsy(line:find("ctx 84", 1, true), "the prefix is gone from the line")
  end)

  it("lets the hook hide the segment with false", function()
    local u = ui([[
      rb.ui.hook.set("statusline.segment", function() return false end, { key = "context" })
    ]])
    assert.falsy(u:statusline():find("84.1k", 1, true))
  end)

  it("takes the id over when init.lua registers it again", function()
    local u = ui([[
      rb.ui.statusline.segment("context", {
        render = function(state)
          local context = state.status and state.status.context
          if not context then return nil end
          return { text = context.percent .. "% of the window", style = "body.dim" }
        end,
      })
    ]])
    local line = u:statusline()
    assert.matches(line, "42%% of the window")
    assert.falsy(line:find("84.1k", 1, true), "the runtime's render stood down")
  end)
end)

describe("adding and hiding a segment", function()
  it("registers a segment and inserts it before another", function()
    local u = ui([[
      rb.ui.statusline.segment("clock", {
        render = function(state)
          return { text = "12:34", style = "body.dim" }
        end,
      })
      rb.ui.statusline.insert("default", "right", "clock", { before = "permission_mode" })
    ]])
    assert.matches(u:statusline(), "12:34 │ %S+%s*$")
  end)

  it("hides a segment with an option", function()
    local u = ui([[
      rb.opt.ui.statusline = { segments = { context = { hide = true } } }
    ]])
    assert.falsy(u:statusline():find("84.1k", 1, true))
  end)
end)

describe("the status segment", function()

  local function line(u, extra)
    local state = { daemon = { connection = { phase = "connected" }, status = "ready" } }
    for key, value in pairs(extra or {}) do
      state[key] = value
    end
    return u:statusline(state)
  end

  it("says nothing for the last event of the daemon", function()
    local u = ui()
    for _, event in ipairs({ "tool ran: read_file", "config reloaded", "renamed: x", "2 agents" }) do
      local text = line(u, { daemon = { connection = { phase = "connected" }, status = event } })
      assert.falsy(text:find(event, 1, true), event)
    end
  end)

  it("says nothing about the model's own work", function()
    local u = ui()
    local text = line(u, { transcript = { streaming = { waiting = true, tools_executing = true } } })
    assert.falsy(text:find("thinking", 1, true))
    assert.falsy(text:find("running", 1, true))
  end)

  it("holds the states the user waits in", function()
    local u = ui()
    assert.matches(line(u, { runs = { active_count = 2 } }), "agents: 2")
    assert.matches(
      line(u, { daemon = { connection = { phase = "connected" }, status = "cancelling…" } }),
      "cancelling…")
    assert.matches(line(u, {
      approval = { batch = { { approval_id = "a", tool_name = "shell" } } },
      transcript = { streaming = { tools_executing = true } },
    }), "paused")
  end)

  it("counts teams and pipelines in the dim body color", function()
    local u = ui()
    local text = line(u, {
      teams = { by_id = { t1 = { member_count = 2 } } },
      pipelines = { active_count = 1 },
    })
    assert.matches(text, "teams: 1")
    assert.matches(text, "pipes: 1")
    local seg = u:eval([[return rb.ui.statusline.segment_render("team_status",
      { teams = { by_id = { t1 = { member_count = 2 } } } })]])
    assert.matches(seg.style, "^body%.dim")
  end)
end)
