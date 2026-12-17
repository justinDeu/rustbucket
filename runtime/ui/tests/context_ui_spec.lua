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

local function shows(text, expected)
  for _, want in ipairs(expected) do
    assert.truthy(text:find(want, 1, true), want .. "\n" .. text)
  end
end

describe("/context", function()
  it("charts legacy categories against their estimated sum and shows occupancy separately", function()
    local u = ui()
    u:receive(status({
      context = { used = 84120, window = 200000, percent = 42 },
      breakdown = { system = 3200, tools = 1900, messages = 15400, attachments = 1600 },
    }))
    u:command("/context")
    local text = screen(u)
    shows(text, {
      "42%", "84,120 used / 200,000 capacity", "115,880 remaining",
      "Last request · estimated input", "System prompt", "Tool schemas", "Transcript", "Attachments",
      "3,200", "1,900", "15,400", "1,600", "Estimated total", "22,100", "100%",
    })
    assert.truthy(text:match("Transcript%s+━[^\n]+15,400%s+70%%"), text)
    assert.truthy(text:match("Tool schemas%s+━[^\n]+1,900%s+9%%"), text)
  end)

  it("shows disjoint request sources, including tiny shares", function()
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
    shows(text, {
      "3,600 remaining", "User messages", "Assistant", "Tool schemas", "Tool calls",
      "Tool results", "Skill catalog", "<1%", "Loaded skills", "Summary", "Framing", "5,000",
    })
    assert.falsy(text:find("Transcript", 1, true))
    assert.truthy(text:match("Tool results%s+━[^\n]+1,000%s+20%%"), text)
    assert.truthy(text:match("Skill catalog%s+╺"), text)
  end)

  it("shows a partial partition without dropping unattributed messages", function()
    local u = ui()
    u:receive(status({
      breakdown = { messages = 600, parts = { user = 200 } },
    }))
    u:command("/context")
    local text = screen(u)
    assert.truthy(text:match("Other messages%s+━[^\n]+400%s+67%%"), text)
    assert.truthy(text:match("Estimated total%s+600%s+100%%"), text)
  end)

  it("shows labeled values at narrow widths when there is no room for per-source bars", function()
    local u = ui({ size = { width = 34, height = 28 } })
    u:receive(status({
      context = { used = 225000, window = 200000, percent = 100 },
      breakdown = { system = 3200, messages = 9600, parts = { user = 9600 } },
    }))
    u:command("/context")
    local text = screen(u)
    shows(text, {
      "113%", "225,000 used", "200,000 capacity", "0 remaining", "25,000 over capacity",
      "System prompt", "3,200", "25%", "User messages", "9,600", "75%", "12,800 tokens",
    })
  end)

  it("keeps unknown occupancy or capacity explicit", function()
    local u = ui()
    u:receive(status({}))
    u:command("/context")
    local text = screen(u)
    shows(text, { "Usage unavailable", "200,000 capacity", "Breakdown unavailable" })
    assert.falsy(text:find("remaining", 1, true), text)
    assert.falsy(text:match("Last known context%s+0%%"), text)

    u:receive(status({ context = { used = 50000 } }))
    u:frame()
    text = screen(u)
    shows(text, { "50,000 used", "Capacity unknown", "Breakdown unavailable" })
    assert.falsy(text:find("remaining", 1, true), text)
  end)

  it("drops a stale breakdown and follows the snapshot while its window is open", function()
    local u = ui()
    u:receive(status({
      context = { used = 20000, window = 200000, percent = 10 },
      breakdown = { system = 2000, tools = 1000, messages = 16000, attachments = 1000 },
    }))
    u:command("/context")
    shows(screen(u), { "10%", "System prompt" })
    u:receive(status({ context = { used = 1000, window = 200000, percent = 1 } }))
    u:frame()
    local text = screen(u)
    shows(text, { "<1%", "Breakdown unavailable" })
    assert.falsy(text:find("System prompt", 1, true), text)

    u:receive(status({
      context = { used = 190000, window = 200000, percent = 95 },
      breakdown = { system = 2000, tools = 1000, messages = 184000, attachments = 3000 },
    }))
    u:frame()
    shows(screen(u), { "95%", "184,000" })
    u:command("/context")
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)
end)
