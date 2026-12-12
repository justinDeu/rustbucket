-- /context: the context window by category, from the status snapshot.

local function ui(opts)
  opts = opts or {}
  opts.size = opts.size or { width = 90, height = 30 }
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local function status(fields)
  local snapshot = {
    context = { used = 0, window = 200000, percent = 0 },
  }
  for key, value in pairs(fields or {}) do
    snapshot[key] = value
  end
  return { StatusChanged = { status = snapshot } }
end

describe("/context", function()
  it("gauges the used share and lists the categories with their share", function()
    local u = ui()
    u:receive(status({
      context = { used = 84120, window = 200000, percent = 42 },
      breakdown = { system = 3200, tools = 1900, messages = 15400, attachments = 1600 },
    }))
    u:command("/context")
    local text = screen(u)
    for _, want in ipairs({
      "42%  84.1k / 200k",
      "breakdown",
      "system prompt", "tools", "transcript", "attachments",
      "3.2k", "1.9k", "15.4k", "1.6k",
      "total", "22.1k", "100%",
    }) do
      assert.truthy(text:find(want, 1, true), want .. "\n" .. text)
    end
    -- 15400 of 22100 is 70%; the shares are of the estimate, not the window.
    assert.truthy(text:find("%s70%%", 1, false), text)
    assert.truthy(text:find("estimated at four bytes a token", 1, true), text)
    assert.truthy(text:find("context%s+━"), text)
  end)

  it("shows the request by role and source, with a separate window remainder", function()
    local u = ui()
    u:receive(status({
      context = { used = 6400, window = 10000, percent = 64 },
      breakdown = {
        system = 1000, tools = 500, messages = 3500, attachments = 0,
        parts = {
          user = 200, assistant = 800, tool_calls = 100, tool_results = 1000,
          skill_list = 49, skills = 400, summary = 900, framing = 51,
        },
      },
    }))
    u:command("/context")
    local text = screen(u)
    for _, want in ipairs({
      "3.6k tokens remaining", "user", "assistant", "tool schemas", "tool calls",
      "tool results", "skill catalog", "<1%", "skills", "summary", "framing", "5k", "100%",
    }) do
      assert.truthy(text:find(want, 1, true), want .. "\n" .. text)
    end
    assert.falsy(text:find("transcript", 1, true))
    assert.truthy(text:find("tool results%s+1k%s+20%%"), text)
  end)

  it("says what the daemon has not reported instead of making it up", function()
    local u = ui()
    u:command("/context")
    local text = screen(u)
    assert.truthy(text:find("no response yet", 1, true), text)
    assert.falsy(text:find("%$"), "no cost figures in a context view")

    u:press("q")
    u:receive(status({ context = { used = 50000 }, breakdown = nil }))
    u:command("/context")
    text = screen(u)
    assert.truthy(text:find("50k", 1, true), text)
    assert.truthy(text:find("the model's window is not known", 1, true), text)
    assert.truthy(text:find("not reported yet", 1, true), text)
  end)

  it("drops a stale breakdown until the next request reports one", function()
    local u = ui()
    u:receive(status({
      context = { used = 84120, window = 200000, percent = 42 },
      breakdown = { system = 1, tools = 1, messages = 1, attachments = 1 },
    }))
    u:command("/context")
    assert.truthy(screen(u):find("system prompt", 1, true))
    -- A rewind or a compaction clears the breakdown with the shape it fit.
    u:receive(status({ context = { used = 1000, window = 200000, percent = 1 } }))
    u:frame()
    local text = screen(u)
    -- The note can wrap inside the window, so match a fragment of its line.
    assert.truthy(text:find("compaction or a rewind", 1, true), text)
    assert.falsy(text:find("system prompt"), text)
  end)

  it("follows the snapshot while it is open and opens once", function()
    local u = ui()
    u:receive(status({
      context = { used = 20000, window = 200000, percent = 10 },
      breakdown = { system = 2000, tools = 1000, messages = 16000, attachments = 1000 },
    }))
    u:command("/context")
    assert.truthy(screen(u):find("10%", 1, true))
    u:receive(status({
      context = { used = 190000, window = 200000, percent = 95 },
      breakdown = { system = 2000, tools = 1000, messages = 184000, attachments = 3000 },
    }))
    u:frame()
    assert.truthy(screen(u):find("95%", 1, true))
    assert.truthy(screen(u):find("184k", 1, true))
    u:command("/context")
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)
end)
