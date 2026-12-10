-- rb.ui.msg through the headless UI: what a route does with a message, what
-- an id means, what the history keeps and how the timeouts run. The specs
-- register views of their own; the views that draw are a component of their
-- own (views_ui_spec.lua).

-- A UI whose `rb.opt.ui.messages` is `config` (a Lua expression), or the
-- shipped defaults when it is nil.
local function ui(config)
  local opts = {}
  if config ~= nil then
    opts.files = { ["init.lua"] = "rb.opt.ui.messages = " .. config }
  end
  return rb.test.ui(opts)
end

-- Register a view that records what it is asked to do in the global `log`:
-- show as { "show", name, text, opts.tag, opts.stop }, update as
-- { "update", name, id, text } and dismiss as { "dismiss", name, id }.
local function spy(u, name)
  u:eval(string.format([==[
    log = {}
    rb.ui.msg.view.register(%q, {
      show = function(msg, opts)
        log[#log + 1] = { "show", %q, msg.text, opts.tag, opts.stop }
      end,
      update = function(id, msg, patch)
        log[#log + 1] = { "update", %q, id, msg.text }
      end,
      dismiss = function(id) log[#log + 1] = { "dismiss", %q, id } end,
    })
  ]==], name, name, name, name))
end

-- The ids the view was asked to take down, sorted.
local function dismissed(u)
  return u:eval([==[
    local out = {}
    for _, entry in ipairs(log) do
      if entry[1] == "dismiss" then out[#out + 1] = entry[3] end
    end
    table.sort(out)
    return out
  ]==])
end

-- The texts of the history, newest first, that `query` holds for.
local function texts(u, query)
  return u:eval(string.format([==[
    local out = {}
    for _, rec in ipairs(rb.ui.msg.history(%s)) do
      out[#out + 1] = rec.text
    end
    return out
  ]==], query or "nil"))
end

describe("routing", function()
  it("shows the first route that holds, none and the catch-all included", function()
    local u = ui([=[{
      routes = {
        { filter = { kind = "progress" }, view = "none" },
        { filter = { level = "error" }, view = "log", opts = { timeout_ms = 8000 } },
        { filter = {}, view = "late" },
      },
    }]=])
    spy(u, "late")
    u:eval([==[
      errors = {}
      rb.ui.msg.view.register("log", {
        show = function(m, opts) errors[#errors + 1] = { m.text, opts.timeout_ms } end,
      })
      local msg = rb.ui.msg
      msg.emit({ text = "indexing", kind = "progress", progress = { pct = 10 } })
      msg.emit({ text = "it broke", level = "error" })
      msg.emit({ text = "plain words" })
    ]==])
    assert.same(u:eval("return errors"), { { "it broke", 8000 } })
    assert.same(u:eval("return log"), { { "show", "late", "plain words", nil, nil } })
    assert.same(texts(u, nil), { "plain words", "it broke", "indexing" })
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
  end)

  it("narrows by every filter field, and by a function", function()
    local u = ui()
    assert.same(u:eval([==[
      local matches = require("rb.ui.msg.routes").matches
      local msg = { text = "a\nb\nc", level = "warn", kind = "daemon", source = "plugin:git" }
      return {
        matches({ kind = "daemon" }, msg),
        matches({ kind = { "progress", "daemon" } }, msg),
        matches({ kind = "notify" }, msg),
        matches({ level = "warn" }, msg),
        matches({ min_level = "warn" }, msg),
        matches({ min_level = "error" }, msg),
        matches({ source = "plugin:git" }, msg),
        matches({ source = "user" }, msg),
        matches({ find = "^a" }, msg),
        matches({ find = "c$" }, msg),
        matches({ find = "nope" }, msg),
        matches({ min_lines = 3 }, msg),
        matches({ min_lines = 4 }, msg),
        matches({ max_lines = 3 }, msg),
        matches({ max_lines = 2 }, msg),
        matches({ any = { { kind = "notify" }, { level = "error" } } }, msg),
        matches({ any = { { kind = "notify" }, { level = "warn" } } }, msg),
        matches({ ["not"] = { kind = "notify" } }, msg),
        matches({ ["not"] = { kind = "daemon" } }, msg),
        matches(function(m) return m.source == "plugin:git" end, msg),
        matches(function() return false end, msg),
        matches({}, msg),
      }
    ]==]), {
      true, true, false,
      true, true, false,
      true, false,
      true, true, false,
      true, false, true, false,
      false, true,
      true, false,
      true, false,
      true,
    })
  end)

  it("skips what a route says to skip, and stop = false hands the view on", function()
    local u = ui([=[{
      routes = {
        { filter = { find = "^steer" }, opts = { skip = true } },
        { filter = { kind = "daemon" }, view = "early", opts = { stop = false, tag = "first" } },
        { filter = {}, view = "late", opts = { tag = "second" } },
      },
    }]=])
    spy(u, "late")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ text = "the daemon spoke", kind = "daemon" })
      msg.emit({ text = "steer: take the wheel" })
    ]==])
    -- The later route takes the view and its key wins each option it names;
    -- the skipped message reaches no view at all.
    assert.same(u:eval("return log"), {
      { "show", "late", "the daemon spoke", "second", false },
    })
    assert.same(texts(u, nil), { "steer: take the wheel", "the daemon spoke" })
  end)

  it("keeps a message no route catches in the history and shows it nowhere", function()
    local u = ui([[{ routes = { { filter = { kind = "progress" }, view = "none" } } }]])
    u:eval([[rb.ui.msg.emit({ text = "plain words" })]])
    assert.equal(u:eval("return #rb.ui.win.list()"), 0)
    assert.same(u:eval("return #rb.ui.msg.history()"), 1)
  end)

  it("raises on a route whose view is not registered", function()
    local u = ui([[{ routes = { { filter = {}, view = "nope" } } }]])
    assert.errors(function() u:eval([[rb.ui.msg.emit({ text = "x" })]]) end, "no view named nope")
  end)
end)

describe("ids", function()
  it("replace in place: one entry, one show, the record kept whole", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "build", text = "compiling", kind = "progress", progress = { pct = 10 } })
      msg.emit({ id = "build", text = "linking", kind = "progress", progress = { pct = 90 } })
    ]==])
    assert.same(u:eval("return log"), {
      { "show", "log", "compiling", nil, nil },
      { "update", "log", "build", "linking" },
    })
    assert.same(u:eval([==[
      local rec = rb.ui.msg.history()[1]
      return { rec.id, rec.text, rec.kind, rec.progress.pct, rec.updates }
    ]==]), { "build", "linking", "progress", 90, 1 })
    assert.same(u:eval("return #rb.ui.msg.history()"), 1)
  end)

  it("merge progress field by field and replace the rest on update", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      local id = msg.emit({ text = "building", progress = { pct = 10, message = "sources" } })
      msg.update(id, { progress = { pct = 50 } })
      msg.update(id, { text = "built" })
      msg.dismiss(id)
    ]==])
    assert.same(u:eval("return log"), {
      { "show", "log", "building", nil, nil },
      { "update", "log", 1, "building" },
      { "update", "log", 1, "built" },
      { "dismiss", "log", 1 },
    })
    assert.same(u:eval([==[
      local rec = rb.ui.msg.history()[1]
      return { rec.text, rec.progress.pct, rec.progress.message, rec.updates, rec.dismissed }
    ]==]), { "built", 50, "sources", 2, true })
  end)

  it("keep a message out of the ring with history = false, in or out", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ text = "unrecorded", history = false })
      msg.emit({ id = "kept", text = "first" })
      msg.emit({ id = "kept", text = "second", history = false })
    ]==])
    assert.same(u:eval("return #rb.ui.msg.history()"), 0)
    assert.same(u:eval("return #log"), 3)
  end)

  it("dismiss one message, or every shown one when the id is nil", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "one", timeout_ms = false })
      msg.emit({ id = "b", text = "two", timeout_ms = false })
      msg.dismiss("b")
      msg.dismiss()
    ]==])
    assert.same(dismissed(u), { "a", "b" })
    assert.same(u:eval([==[
      local flags = {}
      for _, rec in ipairs(rb.ui.msg.history()) do flags[rec.text] = rec.dismissed end
      return flags
    ]==]), { one = true, two = true })
  end)

  it("force kind notify through rb.ui.msg.notify, whatever the table says", function()
    local u = ui([[{ routes = { { filter = { kind = "notify" }, view = "log" } } }]])
    spy(u, "log")
    u:eval([[rb.ui.msg.notify({ text = "done", kind = "progress" })]])
    assert.same(u:eval("return log"), { { "show", "log", "done", nil, nil } })
  end)
end)

describe("the history ring", function()
  it("keeps as many messages as ui.messages.history, the oldest evicted", function()
    local u = ui([[{ history = 2, routes = { { filter = {}, view = "none" } } }]])
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "first" })
      msg.emit({ id = "b", text = "second" })
      msg.emit({ id = "c", text = "third" })
    ]==])
    assert.same(texts(u, nil), { "third", "second" })
    assert.same(u:eval("return #rb.ui.msg.history()"), 2)
  end)

  it("answers a query by field, by limit and by a function", function()
    local u = ui([[{ routes = { { filter = {}, view = "none" } } }]])
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = 1, text = "steered", kind = "command" })
      msg.emit({ id = 2, text = "disk full", level = "error", source = "daemon" })
      msg.emit({ id = 3, text = "careful", level = "warn" })
      msg.emit({ id = 4, text = "all fine", level = "info" })
    ]==])
    assert.same(u:eval([==[
      local function texts(query)
        local out = {}
        for _, rec in ipairs(rb.ui.msg.history(query)) do out[#out + 1] = rec.text end
        return out
      end
      return {
        texts({ kind = "command" }),
        texts({ level = { "warn", "error" } }),
        texts({ min_level = "warn" }),
        texts({ source = "daemon" }),
        texts({ find = "^st" }),
        texts({ limit = 2 }),
        texts(function(rec) return rec.level ~= "info" end),
      }
    ]==]), {
      { "steered" },
      { "careful", "disk full" },
      { "careful", "disk full" },
      { "disk full" },
      { "steered" },
      { "all fine", "careful" },
      { "careful", "disk full" },
    })
  end)

  it("empties the ring with clear, and keeps showing what a view holds up", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "one", timeout_ms = false })
      msg.emit({ id = "b", text = "two", timeout_ms = false })
      msg.clear()
      msg.emit({ id = "b", text = "fresh again" })
    ]==])
    assert.same(texts(u, nil), { "fresh again" })
    assert.same(dismissed(u), {})
    assert.same(#u:eval("return log"), 3, "a clear takes no shown message down")
  end)

  it("reports every change to a listener, until it is removed", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      heard = 0
      local msg = rb.ui.msg
      local handle = msg.on(function() heard = heard + 1 end)
      msg.emit({ id = "a", text = "one", timeout_ms = false })
      msg.update("a", { text = "once" })
      msg.dismiss("a")
      msg.clear()
      handle.remove()
      msg.emit({ text = "unheard" })
    ]==])
    assert.same(u:eval("return heard"), 4)
    assert.errors(function() u:eval("rb.ui.msg.on(1)") end, "rb.ui.msg.on")
  end)
end)

describe("timeouts", function()
  it("take a shown message down at its deadline, and false holds it", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "short", text = "gone soon" })
      msg.emit({ id = "held", text = "stays", timeout_ms = false })
    ]==])
    u:advance(3999)
    assert.same(dismissed(u), {})
    u:advance(1)
    assert.same(dismissed(u), { "short" })
    u:advance(10000)
    assert.same(dismissed(u), { "short" })
  end)

  it("follow the level and the length of the text when nothing sets them", function()
    local u = ui()
    local function auto(text, level)
      return u:eval(string.format("return rb.ui.msg.auto_timeout({ text = %q, level = %q })", text, level))
    end
    -- Short text takes the level's base time.
    assert.equal(4000, auto("saved", "info"))
    assert.equal(4000, auto("saved", "debug"))
    assert.equal(6000, auto("saved", "warn"))
    assert.equal(10000, auto("saved", "error"))
    -- Thirty characters are free, each one after that adds 70 ms.
    assert.equal(4000, auto(("x"):rep(30), "info"))
    assert.equal(4070, auto(("x"):rep(31), "info"))
    assert.equal(4000 + 70 * 70, auto(("x"):rep(100), "info"))
    assert.equal(10000 + 70 * 70, auto(("x"):rep(100), "error"))
    -- Never past the cap.
    assert.equal(30000, auto(("x"):rep(2000), "info"))
    assert.equal(30000, auto(("x"):rep(2000), "error"))
  end)

  it("hold a long message for as long as its length asks, and no longer", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([[rb.ui.msg.emit({ id = "long", text = string.rep("x", 100) })]])
    u:advance(8899)
    assert.same(dismissed(u), {})
    u:advance(1)
    assert.same(dismissed(u), { "long" })
  end)

  it("tell the view how long the message stays, on show and on update", function()
    local u = ui([[{ routes = { { filter = {}, view = "timed" } } }]])
    u:eval([==[
      seen = {}
      rb.ui.msg.view.register("timed", {
        show = function(msg, opts, timing) seen[#seen + 1] = { "show", timing.timeout_ms } end,
        update = function(id, msg, patch, opts, timing) seen[#seen + 1] = { "update", timing.timeout_ms } end,
      })
      rb.ui.msg.emit({ id = "a", text = "short" })
      rb.ui.msg.emit({ id = "b", text = "held", timeout_ms = false })
      rb.ui.msg.emit({ id = "c", text = "bad", level = "error" })
      rb.ui.msg.update("a", { timeout_ms = 1234 })
    ]==])
    assert.same(u:eval("return seen"), {
      { "show", 4000 },
      { "show", false },
      { "show", 10000 },
      { "update", 1234 },
    })
  end)

  it("let a route's timeout_ms hold a message over its own", function()
    local u = ui([[{ routes = { { filter = {}, view = "log", opts = { timeout_ms = 7000 } } } }]])
    spy(u, "log")
    u:eval([[rb.ui.msg.emit({ id = "patient", text = "waits", timeout_ms = 100 })]])
    u:advance(100)
    assert.same(dismissed(u), {})
    u:advance(6899)
    assert.same(dismissed(u), {})
    u:advance(1)
    assert.same(dismissed(u), { "patient" })
  end)

  it("restart when a shown message is updated", function()
    local u = ui([[{ routes = { { filter = {}, view = "log" } } }]])
    spy(u, "log")
    u:eval([[rb.ui.msg.emit({ id = "tick", text = "x", timeout_ms = 100 })]])
    u:advance(99)
    u:eval([[rb.ui.msg.update("tick", { text = "y" })]])
    u:advance(99)
    assert.same(dismissed(u), {})
    u:advance(1)
    assert.same(dismissed(u), { "tick" })
  end)
end)

describe("the views", function()
  it("replace a registered name, and update and dismiss default to no-ops", function()
    local u = ui([[{ routes = { { filter = {}, view = "bare" } } }]])
    u:eval([==[
      log = {}
      rb.ui.msg.view.register("bare", { show = function() log[#log + 1] = "bare" end })
      rb.ui.msg.emit({ id = "one", text = "x", timeout_ms = 50 })
      rb.ui.msg.view.register("bare", { show = function() log[#log + 1] = "full" end })
      rb.ui.msg.emit({ id = "two", text = "y", timeout_ms = 50 })
    ]==])
    -- The first view had no update or dismiss and never raised; the second
    -- took the name over.
    assert.same(u:eval("return log"), { "bare", "full" })
    assert.errors(function()
      u:eval([[rb.ui.msg.view.register("", {})]])
    end)
    assert.errors(function()
      u:eval([[rb.ui.msg.view.register("x", { show = 1 })]])
    end)
    assert.errors(function()
      u:eval([[rb.ui.msg.view.register("x", { update = 1 })]])
    end)
  end)
end)

describe("the toast view", function()
  it("shows a message as one window of the notification band", function()
    local u = ui()
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "hi there", level = "warn", kind = "daemon", timeout_ms = false })
      msg.emit({ id = "b", text = "plain", timeout_ms = false })
    ]==])
    local windows = u:eval([==[
      local out = {}
      for _, w in ipairs(rb.ui.win.list()) do
        out[#out + 1] = { w.z, w.focusable }
      end
      return out
    ]==])
    assert.same(windows, { { 200, false }, { 200, false } })
    local rows = u:text()
    local seen = {}
    for _, row in ipairs(rows) do
      if row:find("hi there", 1, true) then
        seen.hi = true
      end
      if row:find("plain", 1, true) then
        seen.plain = true
      end
    end
    assert.same(seen, { hi = true, plain = true })
  end)

  it("takes a window down at the message's deadline, and closes the gap", function()
    local u = ui()
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "first", timeout_ms = 4000 })
      msg.emit({ id = "b", text = "second", timeout_ms = false })
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 2)
    u:advance(4000)
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
    local rows = u:text()
    local seen = {}
    for _, row in ipairs(rows) do
      if row:find("first", 1, true) then
        seen.first = true
      end
      if row:find("second", 1, true) then
        seen.second = true
      end
    end
    assert.same(seen, { second = true })
  end)

  it("keeps at most `max` windows, and the same id replaces its window", function()
    local u = ui([=[{ routes = {
      { filter = {}, view = "toast", opts = { max = 2, timeout_ms = false } },
    } }]=])
    u:eval([==[
      local msg = rb.ui.msg
      msg.emit({ id = "a", text = "alpha", timeout_ms = false })
      msg.emit({ id = "b", text = "beta", timeout_ms = false })
      msg.emit({ id = "c", text = "gamma", timeout_ms = false })
      msg.emit({ id = "c", text = "gamma, revised", timeout_ms = false })
    ]==])
    assert.equal(u:eval("return #rb.ui.win.list()"), 2)
    assert.equal(u:eval([[return require("rb.ui.msg.views.toast").count()]]), 2)
    local rows = u:text()
    local alpha, revised = false, false
    for _, row in ipairs(rows) do
      if row:find("alpha", 1, true) then
        alpha = true
      end
      if row:find("gamma, revised", 1, true) then
        revised = true
      end
    end
    assert.equal(alpha, false)
    assert.equal(revised, true)
  end)

  it("wraps a long text into rows, capped, with a note of what is left out", function()
    local u = ui([=[{ routes = {
      { filter = {}, view = "toast", opts = { timeout_ms = false, width = 20, max_lines = 2 } },
    } }]=])
    u:eval([[rb.ui.msg.emit({ text = "one two three four five six seven eight", timeout_ms = false })]])
    local rows = u:text()
    local found = false
    for _, row in ipairs(rows) do
      if row:find("more", 1, true) then
        found = true
      end
    end
    assert.equal(found, true)
  end)
end)

describe("what the core refuses", function()
  it("names the field of a message or patch it does not know", function()
    local u = ui()
    local cases = {
      "rb.ui.msg.emit({})",
      "rb.ui.msg.emit({ text = '' })",
      "rb.ui.msg.emit({ title = 'only a title' })",
      "rb.ui.msg.emit({ text = 'x', tone = 'bright' })",
      "rb.ui.msg.emit({ text = 'x', level = 'loud' })",
      "rb.ui.msg.emit({ text = 'x', kind = 'chatter' })",
      "rb.ui.msg.emit({ text = 'x', timeout_ms = 0 })",
      "rb.ui.msg.emit({ text = 'x', timeout_ms = true })",
      "rb.ui.msg.emit({ text = 'x', progress = { pct = 101 } })",
      "rb.ui.msg.emit({ text = 'x', progress = { spin = true } })",
      "rb.ui.msg.emit({ text = 'x', id = {} })",
      "rb.ui.msg.notify('plain words')",
      "rb.ui.msg.update(7, { text = 'x' })",
      "rb.ui.msg.history({ limit = 0 })",
      "rb.ui.msg.history({ nope = true })",
      "rb.ui.msg.history('recent')",
    }
    for _, case in ipairs(cases) do
      assert.errors(function() u:eval("return " .. case) end)
    end
    u:eval([[rb.ui.msg.emit({ text = 'x' })]])
    assert.errors(function() u:eval([[rb.ui.msg.update(1, { tone = 'bright' })]]) end)
  end)

  it("refuses a route or a filter that is not one", function()
    local u = ui()
    local cases = {
      { "require('rb.ui.msg.routes').build({ { filter = { find = '%1' } } }, 't')", "find is not a Lua pattern" },
      { "require('rb.ui.msg.routes').build({ { filter = { min_lines = 4, max_lines = 2 } } }, 't')", "min_lines 4 is above max_lines 2" },
      { "require('rb.ui.msg.routes').build({ { filter = { any = {} } } }, 't')", "must be a list of filters" },
      { "require('rb.ui.msg.routes').build({ { filter = { nope = true } } }, 't')", "filter.nope is not a filter field" },
      { "require('rb.ui.msg.routes').build({ { view = 3 } }, 't')", "must be a non" },
      { "require('rb.ui.msg.routes').build({ { opts = { timeout_ms = 0.5 } } }, 't')", "timeout_ms must be a whole number" },
      { "require('rb.ui.msg.routes').build({ { extra = true } }, 't')", "extra is not a route field" },
      "require('rb.ui.msg.routes').build('list', 't')",
    }
    for _, case in ipairs(cases) do
      local source = type(case) == "table" and case[1] or case
      local pattern = type(case) == "table" and case[2] or nil
      assert.errors(function() u:eval("return " .. source) end, pattern)
    end
  end)

  it("takes a bad ui.messages as a diagnostic, and the defaults stand", function()
    local u = ui([[{ routes = { { filter = { level = "loud" } } } }]])
    local found = false
    for _, d in ipairs(u:diagnostics()) do
      if tostring(d.message):find("ui.messages", 1, true) then
        found = true
      end
    end
    assert.equal(true, found)
    u:eval([[rb.ui.msg.emit({ text = "still here", timeout_ms = false })]])
    assert.equal(u:eval("return #rb.ui.win.list()"), 1)
  end)
end)
