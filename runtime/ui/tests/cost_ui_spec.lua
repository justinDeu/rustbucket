-- /cost: the session's spend by turn and model, from the daemon's ledger.

local function ui(opts)
  opts = opts or {}
  opts.size = opts.size or { width = 100, height = 30 }
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local function usage(fields)
  local u = { input_tokens = 0, output_tokens = 0 }
  for key, value in pairs(fields or {}) do
    u[key] = value
  end
  return u
end

local function turn(at_ms, model, fields)
  local row = {
    at_ms = at_ms,
    provider = "test",
    model = model,
    usage = usage(fields and fields.usage),
    cost_usd = fields and fields.cost_usd or nil,
  }
  return row
end

local function report(fields)
  local event = {
    session_id = "s-1",
    turns = {},
    models = {},
    session_cost = nil,
  }
  for key, value in pairs(fields or {}) do
    event[key] = value
  end
  return { CostReport = event }
end

-- The times come out of the local clock, so the spec asks it for the shape.
local AT_A, AT_B = 1735689600000, 1735689660000

describe("/cost", function()
  it("lists a row per turn and a total row per model, and asks for the report", function()
    local u = ui()
    u:receive(report({
      turns = {
        turn(AT_A, "anthropic/claude-sonnet-4-6", { usage = { input_tokens = 1200, output_tokens = 80, cache_read_tokens = 1000 }, cost_usd = 0.0073 }),
        turn(AT_B, "openai/gpt-5.2", { usage = { input_tokens = 640, output_tokens = 120, cache_creation_tokens = 200 }, cost_usd = nil }),
      },
      models = {
        { provider = "anthropic", model = "anthropic/claude-sonnet-4-6", usage = usage({ input_tokens = 1200, output_tokens = 80, cache_read_tokens = 1000 }), cost_usd = 0.0073 },
        { provider = "openai", model = "openai/gpt-5.2", usage = usage({ input_tokens = 640, output_tokens = 120, cache_creation_tokens = 200 }), cost_usd = nil },
      },
      session_cost = 0.0073,
    }))
    u:command("/cost")
    local text = screen(u)
    for _, want in ipairs({
      os.date("%H:%M:%S", AT_A // 1000),
      os.date("%H:%M:%S", AT_B // 1000),
      "claude-sonnet-4-6", "gpt-5.2",
      "1.2k", "640", "1k", "200",
      "$0.01",
      "2 turns booked", "session $0.01",
    }) do
      assert.truthy(text:find(want, 1, true), want .. "\n" .. text)
    end
    local asked = false
    for _, one in ipairs(u:sent()) do
      if one.CostReport then
        asked = true
      end
    end
    assert.truthy(asked, "the command asks for the report")
  end)

  it("says unknown for a price the catalog does not have, never $0", function()
    local u = ui()
    u:receive(report({
      turns = { turn(AT_A, "openai/gpt-5.2", { usage = { input_tokens = 10, output_tokens = 10 }, cost_usd = nil }) },
      models = { { provider = "openai", model = "openai/gpt-5.2", usage = usage({ input_tokens = 10, output_tokens = 10 }), cost_usd = nil } },
      session_cost = nil,
    }))
    u:command("/cost")
    local text = screen(u)
    assert.truthy(text:find("unknown", 1, true), text)
    assert.truthy(text:find("session cost unknown", 1, true), text)
    assert.falsy(text:find("%$0%.00"), "an unknown price is not $0.00")
  end)

  it("shows the ledger empty before any response is booked", function()
    local u = ui()
    u:command("/cost")
    local text = screen(u)
    assert.truthy(text:find("No responses booked yet", 1, true), text)
    assert.falsy(text:find("turns booked", 1, true), text)
  end)

  it("appends the row a response books while it is open, and opens once", function()
    local u = ui()
    u:receive(report({
      turns = { turn(AT_A, "anthropic/claude-sonnet-4-6", { usage = { input_tokens = 100, output_tokens = 10 }, cost_usd = 0.001 }) },
      models = {},
      session_cost = 0.001,
    }))
    u:command("/cost")
    assert.truthy(screen(u):find("1 turn booked", 1, true))
    u:receive({
      UsageUpdated = {
        turn = usage({ input_tokens = 50, output_tokens = 5 }),
        session_total = usage({ input_tokens = 150, output_tokens = 15 }),
        last_context_tokens = 1200,
        session_cost = 0.0016,
        spend = turn(AT_B, "anthropic/claude-sonnet-4-6", { usage = { input_tokens = 50, output_tokens = 5 }, cost_usd = 0.0006 }),
      },
    })
    u:frame()
    local text = screen(u)
    assert.truthy(text:find("2 turns booked", 1, true), text)
    assert.truthy(text:find(os.date("%H:%M:%S", AT_B // 1000), 1, true), text)
    u:command("/cost")
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)
end)
