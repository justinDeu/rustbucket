-- /status: the session at a glance, from the UI's state.

local function ui(opts)
  opts = opts or {}
  opts.size = opts.size or { width = 120, height = 40 }
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local function status(fields)
  local snapshot = {
    provider = "zai-coding",
    model = "glm-5.3",
    mode = "regular",
    cwd = "/work/rustbucket",
    context = { used = 0, window = 200000, percent = 0 },
    queued_inputs = 0,
    running_jobs = 0,
    running_agents = 0,
  }
  for key, value in pairs(fields or {}) do
    snapshot[key] = value
  end
  return { StatusChanged = { status = snapshot } }
end

describe("/status", function()
  it("shows the session, its usage with gauges and the client", function()
    local u = ui()
    u:receive(status({
      context = { used = 84120, window = 200000, percent = 42 },
      last_usage = { input = 100, cache_read = 79900, cache_write = 4000, output = 120 },
      session_cost = 0.84,
      running_jobs = 1,
      running_agents = 2,
      rate_limits = {
        five_hour = { percent_left = 38.0 },
        weekly = { percent_left = 80.4 },
      },
      git = {
        root = "/work/rustbucket",
        head = { kind = "branch", name = "feat/kit" },
        upstream = { name = "origin/feat/kit", ahead = 2, behind = 0 },
        changes = { staged = 0, unstaged = 3, untracked = 0, conflicts = 0, paths = 3 },
      },
    }))
    u:command("/status")
    local text = screen(u)
    for _, want in ipairs({
      "Session", "glm-5.3", "zai-coding", "regular", "folder      /", "feat/kit ●3 ↑2",
      "Usage", "42%  84.1k / 200k", "$0.84", "38% left", "80% left",
      "Client", "connected", "1 job · 2 agents",
    }) do
      assert.truthy(text:find(want, 1, true), want .. "\n" .. text)
    end
    assert.truthy(text:find("context%s+━"), text)
  end)

  it("says what the UI does not know instead of making it up", function()
    local u = ui()
    u:receive(status({ context = { used = 0 } }))
    u:command("/status")
    local text = screen(u)
    assert.truthy(text:find("no response yet", 1, true), text)
    assert.truthy(text:find("the provider reports none", 1, true), text)
    assert.truthy(text:find("version     not reported to the UI", 1, true), text)
    assert.truthy(text:find("config      not reported to the UI", 1, true), text)
    assert.falsy(text:find("%$0%.00"), "no cost before a response")
  end)

  it("tells a session no response could price from one that cost nothing", function()
    local u = ui()
    u:receive(status({ last_usage = { input = 1, output = 1 } }))
    u:command("/status")
    assert.truthy(screen(u):find("unknown: a response could not be priced", 1, true))
    u:press("q")
    u:receive(status({ last_usage = { input = 1, output = 1 }, session_cost = 0 }))
    u:command("/status")
    assert.truthy(screen(u):find("$0.00  nothing billed", 1, true))
  end)

  it("follows the state while it is open and opens once", function()
    local u = ui()
    u:receive(status({ context = { used = 20000, window = 200000, percent = 10 } }))
    u:command("/status")
    assert.truthy(screen(u):find("10%", 1, true))
    u:receive(status({ context = { used = 190000, window = 200000, percent = 95 } }))
    u:frame()
    assert.truthy(screen(u):find("95%", 1, true))
    u:command("/status")
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)

  it("colors the context gauge by how full the window is", function()
    local u = ui()
    assert.same(u:eval([[
      local function fill(pct)
        local lines = require("rb.ui.status").rows({ status = { context = { used = pct * 2000, window = 200000, percent = pct } } }, 70)
        for _, line in ipairs(lines) do
          if line:text():find("^context") then return line.spans[2].style end
        end
      end
      return { fill(40), fill(85), fill(97) }
    ]]), { "ui.gauge", "ui.gauge.warn", "ui.gauge.err" })
  end)
end)
