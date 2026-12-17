-- The views that draw, the claim that feeds them and the `/messages`
-- window, through the headless UI. What a view does with the screen is
-- asked of the screen (`u:text()`), of the windows (`rb.ui.win.list()`) and
-- of the history, never of a view's own internals.

-- A UI whose `rb.opt.ui.messages` is `config` (a Lua expression), or the
-- shipped defaults when it is nil. A table names the harness options of its
-- own, with the expression under `config`.
local function ui(config)
  local opts = {}
  if type(config) == "string" then
    opts.files = { ["init.lua"] = "rb.opt.ui.messages = " .. config }
  elseif type(config) == "table" then
    for key, value in pairs(config) do
      if key == "config" then
        opts.files = { ["init.lua"] = "rb.opt.ui.messages = " .. value }
      else
        opts[key] = value
      end
    end
  end
  return rb.test.ui(opts)
end

local function screen(u)
  return table.concat(u:text(), "\n")
end

local function has(u, want)
  return screen(u):find(want, 1, true) ~= nil
end

-- The kinds and levels of the history as "kind/level" strings, newest
-- first.
local function kinds(u)
  return u:eval([==[
    local out = {}
    for _, rec in ipairs(rb.ui.msg.history()) do
      out[#out + 1] = rec.kind .. "/" .. rec.level
    end
    return out
  ]==])
end

-- Replace every view the shipped routes name with one that records what it
-- is asked to do: { "view", msg.id } per show. Returns the recording table.
local function spies(u)
  u:eval([==[
    picked = {}
    for _, name in ipairs({ "toast", "mini", "popup", "split", "transcript", "desktop", "none" }) do
      rb.ui.msg.view.register(name, {
        show = function(msg, opts)
          picked[#picked + 1] = { name, msg.id, msg.text, opts.timeout_ms }
        end,
      })
    end
  ]==])
end

describe("the shipped routes", function()
  it("send each kind of message where the design says", function()
    local u = ui()
    spies(u)
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "p", text = "indexing", kind = "progress", progress = { pct = 10 } })
      msg.emit({ id = "e", text = "it broke", level = "error" })
      msg.emit({ id = "c", text = "ran /model", kind = "command", node = { type = "command_notice", title = "model" } })
      msg.emit({ id = "h", text = "attached", kind = "echo" })
      msg.emit({ id = "f", text = "failed", kind = "echo", level = "error" })
      msg.emit({ id = "s", text = "steer: take the wheel" })
      msg.emit({ id = "l", text = "one\ntwo\nthree\nfour\nfive\nsix\nseven" })
      msg.emit({ id = "n", text = "plain words" })
    ]==])
    assert.same(u:eval("return picked"), {
      { "mini", "p", "indexing", nil },
      { "toast", "e", "it broke", nil },
      { "transcript", "c", "ran /model", nil },
      { "none", "h", "attached", nil },
      { "none", "f", "failed", nil },
      { "popup", "l", "one\ntwo\nthree\nfour\nfive\nsix\nseven", false },
      { "toast", "n", "plain words", nil },
    })
    -- Even the failed echo and the skipped steer remain in history.
    assert.equal(u:eval("return #rb.ui.msg.history()"), 8)
  end)
end)

describe("the toast view", function()
  it("keeps a hundred messages in one frame to the band's five windows", function()
    local u = ui()
    u:eval([==[
      for i = 1, 100 do
        rb.ui.msg.emit({ text = "storm " .. i, timeout_ms = false })
      end
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 5)
    assert.equal(u:eval("return #rb.ui.msg.history()"), 100)
    assert.truthy(has(u, "storm 100"))
  end)
end)

-- The toast windows, oldest first: { width, blend } of each.
local function toasts(u)
  return u:eval([==[
    local out = {}
    for _, w in ipairs(rb.ui.win.list()) do
      if w.z == 200 then
        out[#out + 1] = { w.rect and w.rect.width, w.blend }
      end
    end
    return out
  ]==])
end

-- The blend of the one toast on screen.
local function blend(u)
  return toasts(u)[1][2]
end

describe("the toast view's width", function()
  it("is a share of the screen, kept between 48 and 90 cells", function()
    for _, case in ipairs({ { 200, 90 }, { 120, 54 }, { 100, 48 }, { 60, 48 } }) do
      local u = ui({ size = { width = case[1], height = 30 } })
      u:eval([[rb.ui.msg.emit({ text = "hello", timeout_ms = false })]])
      u:text()
      assert.equal(case[2], toasts(u)[1][1], "a screen " .. case[1] .. " wide")
    end
  end)

  it("never passes the screen, and a width option wins", function()
    local u = ui({ size = { width = 30, height = 20 } })
    u:eval([[rb.ui.msg.emit({ text = "hello", timeout_ms = false })]])
    u:text()
    assert.equal(26, toasts(u)[1][1])
    local fixed = ui({
      size = { width = 200, height = 30 },
      config = "{ routes = { { filter = {}, view = 'toast', opts = { width = 30 } } } }",
    })
    fixed:eval([[rb.ui.msg.emit({ text = "hello", timeout_ms = false })]])
    fixed:text()
    assert.equal(30, toasts(fixed)[1][1])
  end)

  it("wraps a sentence a narrow toast would cut, without a note of what is left out", function()
    local u = ui({ size = { width = 120, height = 30 } })
    local words = "Model set to anthropic/claude-opus-5-5 for this session and every turn that follows it"
    u:eval(string.format("rb.ui.msg.emit({ text = %q, timeout_ms = false })", words))
    local text = screen(u)
    -- 54 cells wide: the sentence is one or two rows, never `+N more`.
    assert.truthy(text:find("Model set to anthropic/claude-opus-5-5", 1, true))
    assert.falsy(text:find("more", 1, true))
  end)
end)

describe("the toast view's fade", function()
  it("blends the window toward the screen in six steps before the core takes it down", function()
    local u = ui()
    u:eval([[rb.ui.msg.emit({ id = "a", text = "going away", timeout_ms = 2000 })]])
    u:text()
    assert.equal(0, blend(u))
    -- The last 600 ms: a step every 100 ms, the first at 1400.
    u:advance(1399)
    assert.equal(0, blend(u))
    local seen = {}
    for step = 1, 6 do
      u:advance(step == 1 and 1 or 100)
      seen[#seen + 1] = blend(u)
    end
    assert.same({ 14, 28, 42, 57, 71, 85 }, seen)
    -- At the deadline the window goes; nothing is left half-faded.
    u:advance(99)
    assert.equal(1, #toasts(u))
    u:advance(1)
    assert.equal(0, #toasts(u))
  end)

  it("takes the fade from a short time: a third of it at most", function()
    local u = ui()
    u:eval([[rb.ui.msg.emit({ text = "quick", timeout_ms = 300 })]])
    u:text()
    -- A third of 300 ms is 100: steps of 16 ms are too short to draw.
    u:advance(250)
    assert.equal(0, blend(u))
    u:advance(50)
    assert.equal(0, #toasts(u))
  end)

  it("does not fade a toast that is held, and a fade option of 0 turns it off", function()
    local u = ui()
    u:eval([[rb.ui.msg.emit({ text = "held", timeout_ms = false })]])
    u:text()
    u:advance(60000)
    assert.equal(0, blend(u))
    local plain = ui([=[{ routes = { { filter = {}, view = "toast", opts = { fade_ms = 0 } } } }]=])
    plain:eval([[rb.ui.msg.emit({ text = "plain", timeout_ms = 1000 })]])
    plain:text()
    plain:advance(999)
    assert.equal(0, blend(plain))
    plain:advance(1)
    assert.equal(0, #toasts(plain))
  end)

  it("starts again when the same message is emitted again", function()
    local u = ui()
    u:eval([[rb.ui.msg.emit({ id = "a", text = "again", timeout_ms = 2000 })]])
    u:text()
    u:advance(1700)
    assert.truthy(blend(u) > 0)
    u:eval([[rb.ui.msg.emit({ id = "a", text = "again", timeout_ms = 2000 })]])
    u:text()
    assert.equal(0, blend(u))
    u:advance(1399)
    assert.equal(0, blend(u))
    u:advance(2)
    assert.truthy(blend(u) > 0)
  end)

  it("fades an error as long after its level's own time", function()
    local u = ui()
    u:eval([[rb.ui.msg.emit({ id = "e", text = "it broke", level = "error" })]])
    u:text()
    u:advance(9399)
    assert.equal(0, blend(u))
    u:advance(1)
    assert.equal(14, blend(u))
    u:advance(600)
    assert.equal(0, #toasts(u))
  end)
end)

describe("a toast with a detail", function()
  it("shows the sentence and a pointer, keeps the detail for the history", function()
    local u = ui()
    u:eval([==[
      rb.ui.msg.notify({
        text = "Theme set to nord for this session",
        detail = "-- keep it:\nrb.opt.themes.default = 'nord'",
        timeout_ms = false,
      })
    ]==])
    local text = screen(u)
    assert.truthy(text:find("Theme set to nord for this session", 1, true))
    assert.truthy(text:find("details: /messages", 1, true))
    assert.falsy(text:find("rb.opt.themes", 1, true), "no code in the toast")
    assert.equal("-- keep it:\nrb.opt.themes.default = 'nord'", u:eval("return rb.ui.msg.history()[1].detail"))
  end)

  it("has no pointer without a detail", function()
    local u = ui()
    u:eval([[rb.ui.msg.notify({ text = "plain", timeout_ms = false })]])
    assert.falsy(screen(u):find("/messages", 1, true))
  end)
end)

describe("the mini view", function()
  it("aggregates the live messages into one line, and comes and goes", function()
    local u = ui()
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "linking", kind = "progress", progress = { pct = 40 }, timeout_ms = false })
      msg.emit({ id = "b", text = "testing", kind = "progress", progress = { pct = 90, message = "running tests" }, timeout_ms = false })
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
    assert.truthy(has(u, "running tests"))
    assert.truthy(has(u, "90%"))
    assert.truthy(has(u, "+1"))
    u:eval([==[
      rb.ui.msg.dismiss("a")
      rb.ui.msg.dismiss("b")
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("shows the done glyph and stays until the message is taken down", function()
    local u = ui()
    u:eval([==[
      local id = rb.ui.msg.emit({ text = "built", kind = "progress", timeout_ms = false })
      rb.ui.msg.update(id, { progress = { done = true, message = "built" } })
    ]==])
    assert.truthy(has(u, "✓"))
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)
end)

describe("the popup view", function()
  it("holds a long message in a focusable window, and q takes it down", function()
    local u = ui({ size = { width = 100, height = 40 } })
    u:eval([==[
      rb.ui.msg.emit({ id = "long", text = table.concat({ "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta" }, "\n"), timeout_ms = false })
    ]==])
    local windows = u:eval([==[
      local out = {}
      for _, w in ipairs(rb.ui.win.list()) do
        out[#out + 1] = w.focusable
      end
      return out
    ]==])
    assert.same(windows, { true })
    assert.truthy(has(u, "alpha"))
    assert.truthy(has(u, "eta"))
    u:press("q")
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
    -- The message is history, dismissed with it.
    assert.equal(u:eval([[return rb.ui.msg.history()[1].dismissed]]), true)
  end)

  it("copies the whole text with y, and the newest message replaces the window", function()
    local u = ui({ size = { width = 100, height = 40 } })
    u:eval("copied = nil\nrb.ui.clipboard.copy = function(t) copied = t end")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "one", text = "first\nsecond\nthird\nfourth\nfifth\nsixth\nseventh", timeout_ms = false })
      msg.emit({ id = "two", text = "eighth\nninth\ntenth\neleventh\ntwelfth\nthirteenth\nfourteenth", timeout_ms = false })
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
    assert.truthy(has(u, "fourteenth"))
    u:press("y")
    assert.equal(u:eval("return copied"), "eighth\nninth\ntenth\neleventh\ntwelfth\nthirteenth\nfourteenth")
  end)
end)

describe("the split view", function()
  it("keeps the messages routed to it as a live log", function()
    local u = ui([=[{ routes = {
      { filter = {}, view = "split", opts = { timeout_ms = false } },
    } }]=])
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "first line", timeout_ms = false })
      msg.emit({ id = "b", text = "second line", level = "warn", timeout_ms = false })
      msg.update("a", { text = "first line, revised" })
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
    assert.truthy(has(u, "second line"))
    assert.truthy(has(u, "first line, revised"))
    assert.equal(u:eval([[return #require("rb.ui.msg.views.split").rows()]]), 2)
    -- A dismiss takes nothing out of the log.
    u:eval([[rb.ui.msg.dismiss("a")]])
    assert.equal(u:eval([[return #require("rb.ui.msg.views.split").rows()]]), 2)
  end)
end)

describe("the transcript view", function()
  it("puts a command's answer in the transcript", function()
    local u = ui()
    u:eval([==[
      rb.ui.msg.emit({
        text = "ran /model",
        kind = "command",
        node = { type = "command_notice", title = "the model", lines = { "glm-5.3" } },
      })
    ]==])
    local notices = u:notifications()
    assert.equal(#notices, 1)
    assert.truthy(notices[1]:find("the model", 1, true))
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("reports a text-only command as its first line", function()
    local u = ui([=[{ routes = { { filter = { kind = "command" }, view = "transcript" } } }]=])
    u:eval([[rb.ui.msg.emit({ text = "no node here", kind = "command" })]])
    local notices = u:notifications()
    assert.equal(#notices, 1)
    assert.truthy(notices[1]:find("no node here", 1, true))
  end)
end)

describe("the desktop view", function()
  it("raises the terminal notification and draws nothing", function()
    local u = ui([=[{ routes = {
      { filter = { level = "error" }, view = "desktop" },
    } }]=])
    u:eval("raised = {}\nrb.ui.desktop_notify = function(text, opts) raised[#raised + 1] = { text, opts and opts.title } end")
    u:eval([==[
      rb.ui.msg.emit({ id = "e", text = "it broke", level = "error", title = "build" })
      rb.ui.msg.emit({ id = "q", text = "only words" })
    ]==])
    assert.same(u:eval("return raised"), { { "it broke", "build" } })
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)
end)

describe("the claim on the host's notices", function()
  it("makes each kind of notice a message of its kind", function()
    local u = ui()
    u:eval([==[
      local claim = require("rb.ui.msg.claim").claim
      claim({ text = "the daemon spoke", level = "info", kind = "daemon", source = "daemon", timeout_ms = 4000 })
      claim({ text = "init.lua:3: boom", level = "error", kind = "error", source = "user", timeout_ms = 4000 })
      claim({ text = "attached", level = "info", kind = "echo", source = "ui", timeout_ms = 4000 })
      claim({ text = "ran /model", kind = "command", source = "ui", timeout_ms = 4000,
              node = { type = "command_notice", title = "model" } })
    ]==])
    assert.same(kinds(u), { "command/info", "echo/info", "error/error", "daemon/info" })
    -- The daemon notice and the failed callback are toasts; the command is in
    -- the transcript and the echo nowhere.
    assert.equal(u:eval("return #rb.ui.win.list()"), 2)
    -- The command's answer is in the transcript.
    assert.equal(#u:notifications(), 1)
  end)

  it("collapses a rb.ui.notify into one message per level and text", function()
    local u = ui()
    u:eval([==[
      rb.ui.notify({ text = "built", level = "info" })
      rb.ui.notify({ text = "built", level = "info" })
      rb.ui.notify({ text = "built", level = "error" })
    ]==])
    assert.equal(u:eval("return #rb.ui.msg.history()"), 2)
    assert.same(kinds(u), { "notify/error", "notify/info" })
  end)

  it("sends the terminal notification for a notice that asked for one", function()
    local u = ui()
    u:eval("raised = {}\nrb.ui.desktop_notify = function(text, opts) raised[#raised + 1] = { text, opts and opts.title } end")
    u:eval([[rb.ui.notify({ text = "done", desktop = true })]])
    assert.same(u:eval("return raised"), { { "done", nil } })
    -- The message is shown once, by the toast.
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)

  it("hands the notices back when ui.messages.enabled is false", function()
    local u = ui([[{ enabled = false }]])
    u:eval("raised = {}\nrb.ui.desktop_notify = function(text, opts) raised[#raised + 1] = text end")
    u:eval([==[
      rb.ui.notify({ text = "plain words" })
      rb.ui.notify({ text = "again" })
    ]==])
    -- The native toast stands: the words are on screen, out of the history.
    assert.truthy(has(u, "plain words"))
    assert.truthy(has(u, "again"))
    assert.equal(u:eval("return #rb.ui.msg.history()"), 0)
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("falls back to the native toast when the claim's handler fails", function()
    local u = ui()
    u:eval([==[
      rb.ui.msg.view.register("toast", {
        show = function() error("the view is broken", 0) end,
      })
    ]==])
    u:eval([[rb.ui.notify({ text = "still said" })]])
    assert.truthy(has(u, "still said"))
    local found = false
    for _, d in ipairs(u:diagnostics()) do
      if tostring(d.message):find("msg_claim", 1, true) then
        found = true
      end
    end
    assert.equal(found, true)
  end)
end)
