-- Live blocks: keyed parts of the transcript's bottom that change in place,
-- and their first user, the wait before a failed request is sent again.

local function ui(init)
  return rb.test.ui({ size = { width = 80, height = 24 }, files = { ["init.lua"] = init or "" } })
end

local function screen(u, state)
  return table.concat(u:text("transcript", state), "\n")
end

local function count(text, pattern)
  local n = 0
  for _ in text:gmatch(pattern) do n = n + 1 end
  return n
end

-- One user message, so the transcript is past its welcome screen.
local function conversation(extra)
  local state = {
    transcript = {
      messages = {
        { id = "u1", role = "User", content = { { type = "text", text = "hello" } }, created_at = 1 },
      },
      streaming = { text = "", thinking = "", tool_uses = {}, waiting = false },
    },
  }
  for key, value in pairs(extra or {}) do state.transcript.streaming[key] = value end
  return state
end

describe("rb.ui.live", function()
  it("draws a block under the conversation and changes it in place", function()
    local u = ui()
    u:eval([[rb.ui.live.set("probe.index", { text = "Indexing 3 of 10" })]])
    local text = screen(u, conversation())
    assert.matches(text, "Indexing 3 of 10")
    assert.truthy(text:find("hello", 1, true) < text:find("Indexing", 1, true))

    u:eval([[assert(rb.ui.live.update("probe.index", { text = "Indexing 4 of 10" }))]])
    text = screen(u, conversation())
    assert.equal(0, count(text, "Indexing 3"))
    assert.equal(1, count(text, "Indexing 4 of 10"))

    -- Setting the key again replaces the block; it never adds another.
    u:eval([[rb.ui.live.set("probe.index", { text = "Indexing 5 of 10" })]])
    text = screen(u, conversation())
    assert.equal(1, count(text, "Indexing"))

    assert.equal(true, u:eval([[return rb.ui.live.remove("probe.index")]]))
    assert.equal(0, count(screen(u, conversation()), "Indexing"))
    assert.equal(false, u:eval([[return rb.ui.live.remove("probe.index")]]))
    assert.equal(false, u:eval([[return rb.ui.live.update("probe.index", { text = "x" })]]))
  end)

  it("orders blocks, hides one whose render returns nil and skips one that fails", function()
    local u = ui()
    u:eval([[
      rb.ui.live.set("b.second", { text = "SECOND", order = 60 })
      rb.ui.live.set("a.first", { node = { kind = "line", spans = { "FIRST" } }, order = 40 })
      rb.ui.live.set("c.hidden", { render = function() return nil end })
      rb.ui.live.set("d.broken", { render = function() error("boom") end })
      rb.ui.live.set("e.state", { render = function(ctx)
        return { kind = "text", text = "messages: " .. #ctx.state.transcript.messages }
      end })
    ]])
    local text = screen(u, conversation())
    assert.equal(nil, u:eval([[return rb.ui.live.failures["e.state"] ]]))
    assert.truthy(text:find("FIRST", 1, true) < text:find("messages: 1", 1, true))
    assert.truthy(text:find("messages: 1", 1, true) < text:find("SECOND", 1, true))
    assert.matches(u:eval([[return rb.ui.live.failures["d.broken"] ]]), "boom")
  end)

  it("refuses a block that is not exactly one of text, node or render", function()
    local u = ui()
    local errors = u:eval([[
      local out = {}
      for _, case in ipairs({ {}, { text = "a", node = {} }, { render = 1 }, { text = 3 } }) do
        out[#out + 1] = select(2, pcall(rb.ui.live.set, "k", case))
      end
      out[#out + 1] = select(2, pcall(rb.ui.live.set, "", { text = "a" }))
      return out
    ]])
    assert.matches(errors[1], "exactly one of text, node or render")
    assert.matches(errors[2], "exactly one of text, node or render")
    assert.matches(errors[3], "render must be a function")
    assert.matches(errors[4], "text must be a string")
    assert.matches(errors[5], "non%-empty string")
  end)
end)

-- The view's state while a request waits: the second retry of five, due at
-- second 1000 of the Unix epoch.
local function waiting(now, retry)
  local u = ui()
  u:eval("require('rb.ui.retry_status').now = function() return " .. now .. " end")
  return u, conversation({
    waiting = true,
    retry = retry or {
      attempt = 2, max_retries = 5, cause = "rate_limited", status = 429,
      reason = "Anthropic rate limit reached (HTTP 429): slow down",
      delay_ms = 7000, retry_at = 1000000,
    },
  })
end

describe("the retry block", function()
  it("names the failure, the retry and the time left", function()
    local u, state = waiting(993)
    local text = screen(u, state)
    assert.matches(text, "Rate limited %(429%) · Retry attempt 2/5 · Trying again in 7s")
    assert.matches(text, "Anthropic rate limit reached %(HTTP 429%): slow down")
  end)

  -- A rounded box with a blank row above it, so it touches neither the
  -- spinner nor the input; the blank row under it is the tail's own.
  it("sits in a rounded box with a blank row above and below", function()
    local u, state = waiting(993)
    local rows = u:text("transcript", state)
    local top
    for i, row in ipairs(rows) do
      if row:find("╭", 1, true) then top = i end
    end
    assert.truthy(top)
    assert.matches(rows[top - 1], "^%s*$")
    -- The box is the one status: no spinner row beside it.
    assert.equal(0, count(table.concat(rows, "\n"), "Thinking"))
    assert.matches(rows[top + 1], "^%s*│  ! Rate limited %(429%) · Retry attempt 2/5 · Trying again in 7s%s+│$")
    assert.matches(rows[top + 2], "^%s*│    Anthropic rate limit reached[^│]*│$")
    assert.matches(rows[top + 3], "^%s*╰.*╯$")
    assert.matches(rows[top + 4] or "", "^%s*$")
    -- Every row of the box is as wide as its top.
    local width = utf8.len(rows[top])
    for i = top, top + 3 do
      assert.equal(width, utf8.len(rows[i]))
    end
  end)

  it("keeps the countdown and both sides of the box at 40 columns", function()
    local u = ui()
    local rows = u:eval([[
      local box = require("rb.ui.retry_status").node({
        attempt = 2, max_retries = 5, cause = "rate_limited", status = 429,
        retry_at = 1000000, reason = "please try again later",
      }, 40, 993)
      local rows = {}
      for i, row in ipairs(box.children) do
        local text = ""
        for _, span in ipairs(row.spans) do text = text .. span.text end
        rows[i] = text
      end
      return rows
    ]])
    assert.matches(rows[2], "Rate limited %(429%)")
    assert.matches(rows[3], "Retry attempt 2/5")
    assert.matches(rows[4], "Trying again in 7s")
    for _, row in ipairs(rows) do assert.equal(40, utf8.len(row)) end
  end)

  it("gives the spinner back when the wait is over", function()
    local u = ui()
    u:receive({ ProviderRetry = {
      attempt = 1, max_retries = 3, cause = "rate_limited", status = 429,
      reason = "slow", delay_ms = 2000, retry_at = 2000,
    } })
    assert.equal(0, count(screen(u), "Thinking"))
    assert.equal(1, count(screen(u), "Retry attempt 1/3"))
    u:receive("AssistantMessageStart")
    assert.equal(0, count(screen(u), "Retry attempt 1/3"))
    assert.equal(1, count(screen(u), "Thinking"))
  end)

  it("counts down and says when the wait is over", function()
    local u, state = waiting(996.5)
    assert.matches(screen(u, state), "Retry attempt 2/5 · Trying again in 3500ms")
    for _, pair in ipairs({ { 994.999, "6s" }, { 995, "5000ms" }, { 999.987, "13ms" } }) do
      u, state = waiting(pair[1])
      assert.matches(screen(u, state), "Trying again in " .. pair[2])
    end
    u, state = waiting(1000)
    assert.matches(screen(u, state), "Retry attempt 2/5 · Trying again now")
    u, state = waiting(900)
    assert.matches(screen(u, state), "Retry attempt 2/5 · Trying again in 1m40s")
  end)

  it("names a failure with no status by its cause", function()
    local u, state = waiting(999, {
      attempt = 1, max_retries = 3, cause = "connection",
      reason = "connection reset by peer", delay_ms = 1000, retry_at = 1000000,
    })
    assert.matches(screen(u, state), "Connection failed · Retry attempt 1/3 · Trying again in 1000ms")
  end)

  it("is gone when no request waits", function()
    local u = ui()
    assert.equal(0, count(screen(u, conversation({ waiting = true })), "retry"))
  end)

  -- The events as the daemon sends them: three waits, then the reply. Each
  -- wait replaces the one before, and the reply leaves no line behind.
  it("shows one wait at a time and none once the reply comes", function()
    local u = ui()
    u:eval("require('rb.ui.retry_status').now = function() return 0 end")
    local function retry(attempt)
      u:receive({ ProviderRetry = {
        attempt = attempt, max_retries = 5, cause = "rate_limited", status = 429,
        reason = "fake rate limit reached (HTTP 429)", delay_ms = 2000, retry_at = 2000,
      } })
    end
    for attempt = 1, 3 do
      retry(attempt)
      local text = screen(u)
      assert.equal(1, count(text, "Rate limited %(429%)"))
      assert.matches(text, "Retry attempt " .. attempt .. "/5")
    end
    u:receive("AssistantMessageStart")
    u:receive({ AssistantTextDelta = { text = "made it" } })
    u:receive({ AssistantMessageFinished = { message = {
      id = "a1", role = "Assistant", content = { { type = "text", text = "made it" } }, created_at = 2,
    } } })
    local text = screen(u)
    assert.matches(text, "made it")
    assert.equal(0, count(text, "Rate limited"))
    assert.equal(0, count(text, "Retry attempt %d"))
    assert.equal(0, count(text, "HTTP 429"))
  end)
end)

-- The box takes its colors from the theme's palette roles and tints, so each
-- shipped theme draws it with no entry of its own.
describe("the live box groups", function()
  it("follow every theme's warning and error colors", function()
    local u = ui()
    local themes = u:eval("return rb.ui.theme.list()")
    assert.truthy(#themes > 20)
    for _, theme in ipairs(themes) do
      local id = type(theme) == "table" and (theme.id or theme.name) or theme
      u:eval("rb.ui.theme.set_theme('" .. id .. "')")
      local got = u:eval([[
        local function get(name) return rb.ui.hl.get(name) end
        return {
          warn = get("status.warn").fg, warn_bg = get("ui.badge.warn").bg,
          err = get("ui.badge.err").fg, err_bg = get("ui.badge.err").bg,
          wborder = get("ui.live.warn.border").fg, wfill = get("ui.live.warn.bg").bg,
          wtext = get("ui.live.warn.text"), wdim = get("ui.live.warn.dim"),
          eborder = get("ui.live.error.border").fg, efill = get("ui.live.error.bg").bg,
          etext = get("ui.live.error.text"), body = get("body").fg,
        }
      ]])
      assert.equal(got.warn, got.wborder, id)
      assert.equal(got.warn_bg, got.wfill, id)
      assert.equal(got.warn_bg, got.wtext.bg, id)
      assert.equal(got.warn_bg, got.wdim.bg, id)
      assert.equal(got.body, got.wtext.fg, id)
      assert.truthy(got.wborder and got.wfill, id)
      assert.equal(got.err, got.eborder, id)
      assert.equal(got.err_bg, got.efill, id)
      assert.equal(got.err_bg, got.etext.bg, id)
      assert.truthy(got.warn_bg ~= got.err_bg, id)
    end
  end)

  it("draws an error box in the error groups", function()
    local u = ui()
    local node = u:eval([[
      return rb.ui.live.box({ level = "error", lines = { { "boom" } }, width = 30 })
    ]])
    local styles = {}
    for _, row in ipairs(node.children) do
      for _, span in ipairs(row.spans) do styles[span.style] = true end
    end
    assert.truthy(styles["ui.live.error.border"])
    assert.truthy(styles["ui.live.error.bg"])
    assert.truthy(styles["ui.live.error.text"])
    assert.falsy(styles["ui.live.warn.border"])
  end)
end)
