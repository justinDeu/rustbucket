-- The usage segments as the user meets them: in the default line, through the
-- daemon's status event, and placed by id from an init.lua UI callback.

local WIDE = { size = { width = 200, height = 24 } }

-- A status event the way the daemon sends it.
local function status(fields)
  local snapshot = {
    provider = "anthropic",
    model = "claude-sonnet-5",
    mode = "regular",
    context = { used = 0, window = 200000, percent = 0 },
    queued_inputs = 0,
    running_jobs = 0,
    running_agents = 0,
  }
  for key, value in pairs(fields) do
    snapshot[key] = value
  end
  return { StatusChanged = { status = snapshot } }
end

local function ui(opts)
  opts = opts or {}
  local spec = { size = WIDE.size }
  for key, value in pairs(opts) do
    spec[key] = value
  end
  return rb.test.ui(spec)
end

describe("the default line", function()
  it("shows context and cost for an Anthropic session with cache tokens", function()
    local u = ui()
    u:receive(status({
      context = { used = 84120, window = 200000, percent = 42 },
      last_usage = { input = 100, cache_read = 79900, cache_write = 4000, output = 120 },
      session_cost = 0.84,
    }))
    local line = u:statusline()
    assert.matches(line, "%$0%.84")
    assert.matches(line, "ctx 84.1k/200k %(42%%%)")
    assert.falsy(line:find("5h %d"))
    assert.falsy(line:find("cache %d+%%"), "the cache segment is not in the default list")
  end)

  it("shows the windows and no cost for a subscription session", function()
    local u = ui()
    u:receive(status({
      provider = "openai-chatgpt",
      model = "gpt-5.4",
      context = { used = 27200, window = 272000, percent = 10 },
      session_cost = 0,
      rate_limits = {
        five_hour = { percent_left = 62.0, limit_window_seconds = 18000 },
        weekly = { percent_left = 80.4, limit_window_seconds = 604800 },
      },
    }))
    local line = u:statusline()
    assert.matches(line, "5h 62%% left · wk 80%% left")
    assert.matches(line, "ctx 27.2k/272k %(10%%%)")
    assert.falsy(line:find("$", 1, true), line)
  end)

  it("shows only the count when the model has no known window", function()
    local u = ui()
    u:receive(status({
      provider = "local",
      model = "tiny",
      context = { used = 5050 },
    }))
    local line = u:statusline()
    assert.matches(line, "ctx 5k")
    assert.falsy(line:find("%%"), line)
    assert.falsy(line:find("$", 1, true), line)
  end)

  it("keeps the order context, limits, cost on the left of the line", function()
    local u = ui()
    u:receive(status({
      context = { used = 84000, window = 200000, percent = 42 },
      session_cost = 4.5,
      rate_limits = { five_hour = { percent_left = 50.0 } },
    }))
    local line = u:statusline()
    local context = line:find("ctx 84k/200k", 1, true)
    local limits = line:find("5h 50% left", 1, true)
    local cost = line:find("$4.50", 1, true)
    assert.truthy(limits and cost and context, line)
    assert.truthy(context < limits and limits < cost, line)
    assert.truthy(cost < line:find("? shortcuts", 1, true), "the right group stays at the right edge")
  end)

  it("leaves no diagnostics", function()
    local u = ui()
    u:receive(status({ session_cost = 1.0 }))
    assert.same(u:diagnostics(), {})
  end)
end)

describe("the segments", function()
  local function seg(u, id, snapshot)
    return u:eval(string.format(
      "return rb.ui.statusline.segment_render(%q, %s)",
      id,
      "rb.json.decode(" .. string.format("%q", rb.json.encode({ status = snapshot })) .. ")"
    ))
  end

  it("show the context as real numbers and then the share the daemon worked out", function()
    local u = ui()
    -- Every span rides the segment's `ui.statusline.seg.<id>` base group,
    -- stacked under the style its part picked.
    local base = "+ui.statusline.seg.context"
    local one = seg(u, "context", { context = { used = 24123, window = 200000, percent = 12 } })
    assert.equal(one.text, "ctx 24.1k/200k (12%)")
    assert.equal(one.spans[1].text, "ctx 24.1k/200k")
    assert.equal(one.spans[1].style, "body" .. base)
    assert.equal(one.spans[2].text, " (12%)")
    assert.equal(one.spans[2].style, "body.dim" .. base)
    assert.equal(seg(u, "context", { context = { used = 842, window = 8000, percent = 11 } }).text, "ctx 842/8k (11%)")
    assert.equal(seg(u, "context", { context = { used = 1500000, window = 2000000, percent = 75 } }).text, "ctx 1.5M/2M (75%)")
    assert.equal(seg(u, "context", { context = { used = 5 } }).text, "ctx 5")
    assert.falsy(seg(u, "context", { context = { used = 0 } }))
    assert.falsy(seg(u, "context", {}))
  end)

  it("turn the context to the warning color at 80 percent and the error color at 95", function()
    local u = ui()
    local base = "+ui.statusline.seg.context"
    local function style(pct)
      return seg(u, "context", { context = { used = pct, window = 100, percent = pct } }).style
    end
    assert.equal(style(1), "body" .. base)
    assert.equal(style(79), "body" .. base)
    assert.equal(style(80), "status.warn" .. base)
    assert.equal(style(94), "status.warn" .. base)
    assert.equal(style(95), "status.err" .. base)
    assert.equal(style(100), "status.err" .. base)
    -- The share follows the number's color once it warns.
    local hot = seg(u, "context", { context = { used = 85, window = 100, percent = 85 } })
    assert.equal(hot.spans[2].style, "status.warn" .. base)

    local early = ui({ opts = { ["usage-status"] = { warn_context_pct = 40, error_context_pct = 70 } } })
    local function early_style(pct)
      return seg(early, "context", { context = { used = pct, window = 100, percent = pct } }).style
    end
    assert.equal(early_style(39), "body" .. base)
    assert.equal(early_style(40), "status.warn" .. base)
    assert.equal(early_style(69), "status.warn" .. base)
    assert.equal(early_style(70), "status.err" .. base)
  end)

  it("hide the cost until something is billed and format small and large sums", function()
    local u = ui()
    local function cost(value)
      local one = seg(u, "cost", { session_cost = value })
      return one and one.text
    end
    assert.falsy(cost(nil))
    assert.falsy(cost(0))
    assert.equal(cost(0.0003), "<$0.01")
    assert.equal(cost(0.3), "$0.30")
    assert.equal(cost(4.5), "$4.50")
    assert.equal(cost(120), "$120")
    assert.equal(cost(12000), "$12.0k")
  end)

  it("follow cost_decimals", function()
    local u = ui({ opts = { ["usage-status"] = { cost_decimals = 0 } } })
    assert.equal(seg(u, "cost", { session_cost = 4.5 }).text, "$4")
    assert.equal(seg(u, "cost", { session_cost = 0.2 }).text, "<$1")
    local four = ui({ opts = { ["usage-status"] = { cost_decimals = 4 } } })
    assert.equal(seg(four, "cost", { session_cost = 0.00031 }).text, "$0.0003")
    assert.equal(seg(four, "cost", { session_cost = 0.00001 }).text, "<$0.0001")
  end)

  it("show the subscription windows and warn when one runs low", function()
    local u = ui()
    local base = "+ui.statusline.seg.limits"
    local function limits(five, week)
      local one = seg(u, "limits", { rate_limits = { five_hour = five, weekly = week } })
      return one
    end
    local both = limits({ percent_left = 62.0 }, { percent_left = 80.4 })
    assert.equal(both.text, "5h 62% left · wk 80% left")
    assert.equal(both.spans[1].style, "body.dim" .. base)
    -- A window warns at 80 percent used (20 left) and fails at 95 (5 left).
    local function styles(five, week)
      local one = limits({ percent_left = five }, { percent_left = week })
      return one.spans[1].style, one.spans[3].style
    end
    assert.same({ styles(21.0, 50.0) }, { "body.dim" .. base, "body.dim" .. base })
    assert.same({ styles(20.0, 5.0) }, { "status.warn" .. base, "status.err" .. base })
    assert.same({ styles(4.0, 19.0) }, { "status.err" .. base, "status.warn" .. base })
    assert.equal(limits(nil, { percent_left = 90.0 }).text, "wk 90% left")
    assert.falsy(limits(nil, nil))
    assert.falsy(limits({}, {}))
    assert.falsy(seg(u, "limits", {}))
  end)

  it("show how much of the last prompt the cache served", function()
    local u = ui()
    local function cache(split)
      local one = seg(u, "cache", { last_usage = split })
      return one and one.text
    end
    assert.equal(cache({ input = 100, cache_read = 79900, cache_write = 4000, output = 1 }), "cache 95%")
    assert.equal(cache({ input = 1000, cache_read = 0, cache_write = 9000, output = 1 }), "cache 0%")
    assert.equal(cache({ input = 4000, cache_read = 12000, cache_write = 0, output = 1 }), "cache 75%")
    -- No cache tokens at all: the provider reports none, a 0% would mislead.
    assert.falsy(cache({ input = 4000, cache_read = 0, cache_write = 0, output = 1 }))
    assert.falsy(cache({ input = 0, cache_read = 0, cache_write = 0, output = 0 }))
    assert.falsy(cache(nil))
  end)

  it("hide on a state with no status at all", function()
    local u = ui()
    for _, id in ipairs({ "context", "cost", "limits", "cache" }) do
      assert.falsy(u:eval(string.format("return rb.ui.statusline.segment_render(%q, {})", id)), id)
    end
  end)
end)

describe("the options", function()
  local function with(opts)
    return ui({ opts = { ["usage-status"] = opts } })
  end

  local function fed(u)
    u:receive(status({
      context = { used = 84000, window = 200000, percent = 42 },
      last_usage = { input = 100, cache_read = 900, cache_write = 0, output = 1 },
      session_cost = 4.5,
      rate_limits = { five_hour = { percent_left = 50.0 } },
    }))
    return u:statusline()
  end

  it("choose which segments the default line gets, and their order", function()
    local line = fed(with({ segments = { "cache", "context" } }))
    assert.matches(line, "cache 90%%")
    assert.matches(line, "ctx 84k/200k")
    assert.falsy(line:find("%$%d"))
    assert.falsy(line:find("5h %d"))
    assert.truthy(line:find("cache 90%", 1, true) < line:find("ctx 84k", 1, true))
  end)

  it("take an empty list to put none in", function()
    local line = fed(with({ segments = {} }))
    assert.falsy(line:find("ctx %d+%%"))
    assert.falsy(line:find("%$%d"))
    assert.falsy(line:find("5h %d"))
  end)

  it("move the segments to another group", function()
    local line = fed(with({ group = "right", segments = { "context" } }))
    -- A segment goes to the end of its group.
    assert.truthy(line:find("ctx 84k", 1, true) > line:find("? shortcuts", 1, true), line)
  end)

  it("can be configured from init.lua declarations", function()
    local u = ui({
      files = {
        ["init.lua"] = [[
          rb.opt.usage_status.segments = { "cost" }]],
      },
    })
    local line = fed(u)
    assert.matches(line, "%$4%.50")
    assert.falsy(line:find("ctx", 1, true))
  end)

  it("keep their segments when init.lua inserts another", function()
    local u = ui({
      files = {
        ["init.lua"] = [[
          rb.ui.statusline.insert("default", "right", "effort")]],
      },
    })
    local line = fed(u)
    assert.matches(line, "ctx 84k/200k")
    assert.matches(line, "%$4%.50")
  end)

  it("refuse a value of the wrong kind, and the defaults stand", function()
    local u = ui({
      opts = { ["usage-status"] = { warn_context_pct = "high", cost_decimals = 9 } },
    })
    local line = fed(u)
    assert.matches(line, "%$4%.50")
    assert.matches(line, "ctx 84k/200k")
  end)
end)

describe("an init.lua that replaces the statusline", function()
  local OWNER = [[
    rb.opt.usage_status.segments = rb.json.array({})
    rb.ui.panel.replace("statusline", {
      description = "mine",
      render = function(ctx)
        local spans = {}
        for _, id in ipairs({ "context", "cost", "limits", "cache", "nope" }) do
          local seg = rb.ui.statusline.segment_render(id, ctx.state)
          spans[#spans + 1] = {
            text = "[" .. (seg and seg.text or "-") .. "]",
            style = seg and seg.style,
          }
        end
        return { kind = "line", spans = spans }
      end,
    })
  ]]

  it("places the segments by id", function()
    local u = ui({ files = { ["init.lua"] = OWNER } })
    u:receive(status({
      context = { used = 84000, window = 200000, percent = 42 },
      last_usage = { input = 100, cache_read = 900, cache_write = 0, output = 1 },
      session_cost = 0.84,
      rate_limits = { five_hour = { percent_left = 62.0 }, weekly = { percent_left = 80.0 } },
    }))
    local rows = u:text("statusline")
    assert.matches(table.concat(rows, "\n"), "%[ctx 84k/200k %(42%%%)%]%[%$0%.84%]%[5h 62%% left · wk 80%% left%]%[cache 90%%%]%[%-%]")
    assert.same(u:diagnostics(), {})
  end)

  it("shows a hidden segment as nothing", function()
    local u = ui({ files = { ["init.lua"] = OWNER } })
    local rows = u:text("statusline", { status = { context = {}, session_cost = 0 } })
    assert.matches(table.concat(rows, "\n"), "%[%-%]%[%-%]%[%-%]%[%-%]%[%-%]")
  end)

  it("keeps the options it sets", function()
    local u = ui({
      files = {
        ["init.lua"] = [[
          rb.opt.usage_status = { segments = rb.json.array({}), cost_decimals = 3 }
          rb.ui.panel.replace("statusline", {
            description = "mine",
            render = function(ctx)
              local seg = rb.ui.statusline.segment_render("cost", ctx.state)
              return { kind = "line", spans = { { text = "[" .. (seg and seg.text or "-") .. "]", style = seg and seg.style } } }
            end,
          })
        ]],
      },
    })
    local rows = u:text("statusline", { status = { session_cost = 0.1234 } })
    assert.matches(table.concat(rows, "\n"), "%[%$0%.123%]")
  end)
end)

describe("the plugin", function()
  it("takes its segments out when disabled, and the line still draws", function()
    local u = ui({
      files = { ["init.lua"] = [[
        rb.opt.usage_status.enabled = false]] },
    })
    u:receive(status({
      context = { used = 84000, window = 200000, percent = 42 },
      session_cost = 4.5,
    }))
    local line = u:statusline()
    assert.falsy(line:find("ctx", 1, true), line)
    assert.falsy(line:find("$", 1, true), line)
    assert.matches(line, "? shortcuts")
    -- A plugin the spec turned off is not an error.
    assert.same(u:diagnostics(), {})
  end)

  it("reports a segment nobody registered and still shows the others", function()
    local u = ui({ opts = { ["usage-status"] = { segments = { "context", "nonesuch" } } } })
    u:receive(status({ context = { used = 84000, window = 200000, percent = 42 } }))
    assert.matches(u:statusline(), "ctx 84k/200k")
    local found = false
    for _, d in ipairs(u:diagnostics()) do
      if d.message:find("nonesuch", 1, true) then found = true end
    end
    assert.truthy(found, "a diagnostic names nonesuch")
  end)
end)
