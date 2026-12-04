-- Daemon swaps and updates as the default UI shows them: the status
-- segments, the reconnect banner and the parked selfdev_reload block.

local WIDE = { size = { width = 200, height = 24 } }

local BUILD = "0.1.0-main.1412+b077d665"

local function swap(event)
  return { DaemonSwap = { event = event } }
end

local function waiting()
  return swap({
    kind = "waiting",
    generation = 3,
    elapsed_ms = 31000,
    wait = {
      { kind = "turn", session = "s1", title = "fix the build", since = 1 },
      { kind = "job", session = "s2", title = "cargo test", since = 2, pid = 4242 },
      { kind = "monitor", session = "s1", title = "watch the build", since = 3, id = "mon-1" },
    },
  })
end

describe("the swap segment", function()
  it("says what a swap waits for, then the switch", function()
    local u = rb.test.ui(WIDE)
    u:receive(waiting())
    assert.matches(u:statusline(), "swap waits for 3")
    u:receive(swap({ kind = "switching", generation = 3, to_build = BUILD }))
    assert.matches(u:statusline(), "switching to 1412")
  end)

  it("shows the reconnect banner while the daemon restarts", function()
    local u = rb.test.ui(WIDE)
    u:receive({ Restarting = { to_build = BUILD } })
    assert.matches(u:statusline(), "reconnecting to 1412")
  end)

  it("shows a staged update", function()
    local u = rb.test.ui(WIDE)
    u:receive({ Update = { event = { kind = "staged", sequence = 1412, version = BUILD } } })
    assert.matches(u:statusline(), "update staged")
  end)

  it("shows nothing when nothing happens", function()
    local u = rb.test.ui(WIDE)
    assert.falsy(u:statusline():find("swap", 1, true))
    assert.falsy(u:statusline():find("update", 1, true))
  end)
end)

describe("the parked reload block", function()
  it("lists what the swap waits for, then the outcome", function()
    local u = rb.test.ui(WIDE)
    u:receive(waiting())
    local parked = u:eval([[
      local update = require("rb.ui.update")
      local node = update.reload_card({ phase = "parked", generation = 3 }, "")
      local lines = {}
      for _, row in ipairs(node.children) do
        local text = ""
        for _, span in ipairs(row.spans) do text = text .. span.text end
        lines[#lines + 1] = text
      end
      return table.concat(lines, "\n")
    ]])
    assert.matches(parked, "Reloading the daemon")
    assert.matches(parked, "waiting for 3 pieces of work")
    assert.matches(parked, "watch the build %[mon%-1%]")
    assert.matches(parked, "fix the build")
    assert.matches(parked, "cargo test pid 4242")
    assert.matches(parked, "/swap cancel")
    local done = u:eval([[
      local update = require("rb.ui.update")
      local node = update.reload_card({ phase = "complete" }, "Reload complete. The daemon now runs X.")
      return node.children[1].spans[2].text .. " / " .. node.children[2].spans[1].text
    ]])
    assert.equal(done, "Daemon reloaded / Reload complete. The daemon now runs X.")
  end)

  it("reads a build's sequence", function()
    local u = rb.test.ui(WIDE)
    assert.equal(u:eval([[return require("rb.ui.update").short_build("]] .. BUILD .. [[")]]), "1412")
    assert.equal(u:eval([[return require("rb.ui.update").short_build("0.1.0+4e29f7e")]]), "0.1.0+4e29f7e")
  end)
end)

describe("the selfdev segment", function()
  it("marks a session with self-dev rights", function()
    local u = rb.test.ui(WIDE)
    u:receive({ StatusChanged = { status = { provider = "p", model = "m", mode = "regular", self_dev = true } } })
    assert.matches(u:statusline(), "self%-dev")
  end)
end)
