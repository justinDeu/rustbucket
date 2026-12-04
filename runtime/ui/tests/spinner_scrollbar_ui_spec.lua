-- The spinner clock and the scrollbars: one clock behind every spinner, the
-- glyphs every scrollbar shares, and the transcript's own bar, painted by the
-- runtime.

local function ui(init)
  return rb.test.ui({ size = { width = 80, height = 24 }, files = { ["init.lua"] = init or "" } })
end

-- The state a waiting turn leaves: no messages, the first token still to come.
local function waiting_state(frame)
  return {
    ui = { spinner = frame },
    transcript = {
      messages = {},
      streaming = { text = "", thinking = "", tool_uses = {}, waiting = true },
    },
  }
end

describe("the spinner clock", function()
  it("puts the frame the transcript shows in state.ui.spinner", function()
    local u = ui()
    local text = table.concat(u:text("transcript", waiting_state("⠸")), "\n")
    assert.matches(text, "⠸ Thinking%.%.%.")
    -- Frames are data: whatever the clock's list holds shows.
    assert.matches(table.concat(u:text("transcript", waiting_state("x")), "\n"), "x Thinking%.%.%.")
  end)

  it("takes its frames and its pace from rb.opt.ui.spinner", function()
    local u = ui([[
      rb.opt.ui.spinner = { frames = { "a", "b" }, interval_ms = 250 }
    ]])
    assert.same(u:eval([[
      local clock = rb.ui.spinner()
      return { clock.interval_ms, clock.frame == "a" or clock.frame == "b" }
    ]]), { 250, true })
  end)

  it("refuses the removed spinner_ms, naming what replaced it", function()
    local u = ui([[
      removed = select(2, pcall(function() rb.opt.ui.timing.spinner_ms = 5 end))
    ]])
    assert.matches(u:eval("return removed"), "rb%.opt%.ui%.spinner%.interval_ms")
  end)
end)

describe("the scrollbar glyphs", function()
  it("every scrollbar draws with, come from rb.opt.ui.scrollbar", function()
    local u = ui([[rb.opt.ui.scrollbar = { track = ".", thumb = "#" }]])
    assert.same(u:eval([[
      local bar = require("rb.ui.kit.scroll").bar(1, 6, 30)
      local parts = {}
      for _, child in ipairs(bar.children) do parts[#parts + 1] = child.text end
      return parts
    ]]), { "#", string.rep(".", 5, "\n") })
  end)
end)

describe("the transcript's scrollbar", function()
  it("stays away unless rb.opt.ui.transcript.scrollbar turns it on", function()
    local messages = {}
    for i = 1, 40 do
      messages[i] = { id = "m" .. i, role = "Assistant", content = {
        { type = "text", text = "saying " .. i },
      }, created_at = i }
    end
    local bar_of = function(u)
      -- The cold build is time-sliced; draw until it settles.
      for _ = 1, 60 do
        local rows = u:text()
        local track, thumb = 0, 0
        for _, row in ipairs(rows) do
          local last = row:sub(-1)
          if last == "." then track = track + 1 elseif last == "#" then thumb = thumb + 1 end
        end
        if thumb > 0 then return track, thumb end
      end
      return 0, 0
    end
    local off = ui([[rb.opt.ui.scrollbar = { track = ".", thumb = "#" }]])
    for _, message in ipairs(messages) do
      off:receive({ MessageAdded = { message = message } })
    end
    local track, thumb = bar_of(off)
    assert.same({ 0, 0 }, { track, thumb }, "the bar is off unless the option turns it on")

    local on = ui([[
      rb.opt.ui.transcript.scrollbar = { enabled = true, auto_hide_ms = 0 }
      rb.opt.ui.scrollbar = { track = ".", thumb = "#" }
    ]])
    for _, message in ipairs(messages) do
      on:receive({ MessageAdded = { message = message } })
    end
    track, thumb = bar_of(on)
    assert.truthy(track > 0, "the track shows")
    assert.truthy(thumb > 0, "the thumb shows")
  end)

  it("declares its groups as links to the scrollbar's", function()
    local u = ui()
    assert.same(
      { link = "ui.scrollbar" },
      u:eval([[return rb.ui.hl.get("ui.transcript.scrollbar", { link = true })]]))
    assert.same(
      { link = "ui.scrollbar.thumb" },
      u:eval([[return rb.ui.hl.get("ui.transcript.scrollbar.thumb", { link = true })]]))
  end)
end)
