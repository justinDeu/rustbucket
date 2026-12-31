-- Thinking blocks: one dim line by default, in the transcript and while they
-- stream, `rb.opt.ui.transcript.roles.thinking.collapsed`, and <C-o>, which
-- flips them all in place (runtime/doc/ui.md, "Thinking").

local LONG = "Weighing the two ways to split the parser module so that the lexer stays"
  .. " independent of the grammar tables"

local function ui(init, width)
  return rb.test.ui({
    size = { width = width or 70, height = 40 },
    files = { ["init.lua"] = init or "" },
  })
end

local function add(u, id, role, content)
  u:receive({ MessageAdded = { message = { id = id, role = role, content = content, created_at = 1 } } })
end

-- One finished turn: a thinking block of three lines, then the answer.
local function finished(u)
  add(u, "u1", "User", { { type = "text", text = "split the parser" } })
  add(u, "a1", "Assistant", {
    { type = "thinking", text = "First line of the reasoning.\n" .. LONG .. "\nLast reasoning line." },
    { type = "text", text = "Done, the parser is split." },
  })
end

local function text(u) return table.concat(u:text(), "\n") end

-- The screen's rows that hold `needle`.
local function rows_with(u, needle)
  local out = {}
  for _, row in ipairs(u:text()) do
    if row:find(needle, 1, true) then out[#out + 1] = row end
  end
  return out
end

describe("collapsed thinking", function()
  it("draws one line: the label and the latest thinking text", function()
    local u = ui()
    finished(u)
    local screen = text(u)
    assert.matches(screen, "Thinking  Last reasoning line%.")
    assert.falsy(screen:find("First line of the reasoning"))
    assert.matches(screen, "Done, the parser is split%.")
  end)

  it("cuts the preview to the width with an ellipsis", function()
    local u = ui(nil, 50)
    add(u, "a1", "Assistant", { { type = "thinking", text = LONG } })
    local rows = rows_with(u, "Thinking")
    assert.equal(1, #rows)
    assert.matches(rows[1], "Thinking  Weighing the two ways[^\n]*…")
    assert.falsy(rows[1]:find("grammar tables"))
  end)

  it("cuts between whole emoji and keeps a custom line count", function()
    local u = ui()
    local spans = u:eval([[
      local node = rb.ui.renderer.render("content.thinking", { text = "one\n❤️❤️❤️❤️\n" }, {
        fold = { foldable = true, open = false }, thinking = { folded = "%d" }, width = 10,
      })
      return node.children[1].spans
    ]])
    assert.equal("2", spans[2].text)
    assert.equal("  ❤️…", spans[3].text)
  end)

  it("follows the stream and keeps the line once the message commits", function()
    local u = ui()
    add(u, "u1", "User", { { type = "text", text = "go" } })
    u:receive("AssistantMessageStart")
    u:eval("tick = 0; rb.ui.monotonic_ms = function() return tick end")
    u:receive({ AssistantThinkingDelta = { text = "Reading the lexer.\nSecond" } })
    local streaming = text(u)
    assert.matches(streaming, "Thinking  R")
    assert.falsy(streaming:find("Reading the lexer"))
    assert.falsy(streaming:find("Second"))
    u:receive({ AssistantThinkingDelta = { text = " thoughts arrive here" } })
    u:eval("tick = 500")
    assert.matches(text(u), "Thinking  Reading the lexer%.")
    u:receive({ AssistantThinkingSummary = { text = "Checking lexer coverage." } })
    u:eval("tick = 3500")
    assert.falsy(text(u):find("Reading the lexer%."))
    u:eval("tick = 3700")
    assert.matches(text(u), "Thinking  C")
    u:eval("tick = 4200")
    assert.matches(text(u), "Thinking  Checking lexer coverage%.")
    u:receive({ AssistantTextDelta = { text = "Answer." } })
    u:receive({ AssistantMessageFinished = { message = {
      id = "a1", role = "Assistant", created_at = 1,
      content = {
        { type = "thinking", text = "Reading the lexer.\nSecond thoughts arrive here" },
        { type = "text", text = "Answer." },
      },
    } } })
    assert.matches(text(u), "Thinking  Checking lexer coverage%.")
    assert.falsy(text(u):find("Second"))
    u:press("<C-o>")
    assert.matches(text(u), "Second thoughts arrive here")
  end)

  it("types whole graphemes, holds, erases and settles on the newest sentence", function()
    local u = ui()
    local steps = u:eval([[
      local p, s, tick = require("rb.ui.thinking_preview"), {}, 0
      rb.ui.monotonic_ms = function() return tick end
      local first = "❤️ Reading the parser."
      local both = first .. " Checking lexer coverage. And then"
      local a = p.frame(s, first, 45)
      tick = 3000
      local b = p.frame(s, both, 45)
      tick = 3400
      local c = p.frame(s, both, 45)
      tick = 3700
      local d = p.frame(s, both, 45)
      tick = 4200
      return { a, b, c, d, p.frame(s, both, 45), p.frame(s, "Opening the tests.", 45) }
    ]])
    assert.same({ "❤️", "❤️ Reading the parser.", "❤️ Reading the parser", "C", "Checking lexer coverage.", "O" }, steps)
  end)

  it("skips tail fragments and preserves whole headings and file names", function()
    local u = ui()
    assert.same({ "Reading src/main.rs for tests.", "Checking lexer coverage", "" }, u:eval([[
      local p = require("rb.ui.thinking_preview")
      return { p.excerpt("Reading src/main.rs for tests. And done. More"),
        p.excerpt("**Checking lexer coverage**\nNext"),
        p.excerpt("Next", true) }
    ]]))
  end)

  it("never carries an excerpt to a different committed block", function()
    local u = ui()
    assert.truthy(u:eval([[
      local p = require("rb.ui.thinking_preview")
      local ctx = { vm = { index = 4 } }
      p.bind(ctx, {}, 1, true)
      p.frame(ctx.preview, "Reading the parser.", 25)
      ctx.vm.message_id = "a1"
      p.bind(ctx, { text = "Checking the tests." }, 1, false)
      return ctx.excerpt == nil
    ]]))
  end)

  it("opens in full with collapsed = false", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { collapsed = false } }")
    finished(u)
    local screen = text(u)
    assert.matches(screen, "First line of the reasoning%.")
    assert.matches(screen, "Last reasoning line%.")
  end)

  it("takes the label from roles.thinking.folded", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { folded = 'Reasoning' } }")
    finished(u)
    assert.matches(text(u), "Reasoning  Last reasoning line%.")
  end)
end)

describe("the thinking toggle", function()
  it("shows and folds every block in place, keeping the mode and the input", function()
    local u = ui()
    finished(u)
    u:paste("half a reply")
    u:press("<C-o>")
    local open = text(u)
    assert.matches(open, "First line of the reasoning%.")
    assert.matches(open, "grammar tables")
    assert.matches(open, "half a reply")
    assert.equal("insert", u:frame().state.mode)

    u:press("<C-o>")
    local folded = text(u)
    assert.falsy(folded:find("First line of the reasoning"))
    assert.matches(folded, "Thinking  Last reasoning line%.")
    assert.matches(folded, "half a reply")
    assert.equal("insert", u:frame().state.mode)
  end)

  it("opens thinking that streams in after the toggle", function()
    local u = ui()
    add(u, "u1", "User", { { type = "text", text = "go" } })
    u:press("<C-o>")
    u:receive("AssistantMessageStart")
    u:receive({ AssistantThinkingDelta = { text = "Analyzing the lexer.\nBeta line" } })
    assert.matches(text(u), "Analyzing the lexer%.")
    assert.matches(text(u), "Beta line")
    -- Folding again reaches the block that is streaming.
    u:press("<C-o>")
    assert.matches(text(u), "Thinking  A")
    assert.falsy(text(u):find("Beta line"))
  end)

  it("opens the next committed block while on, and keeps folding while off", function()
    local u = ui()
    finished(u)
    u:press("<C-o>")
    add(u, "a2", "Assistant", {
      { type = "thinking", text = "Second turn reasoning one.\nSecond turn reasoning two." },
      { type = "text", text = "Second answer." },
    })
    assert.matches(text(u), "Second turn reasoning one%.")
    u:press("<C-o>")
    assert.falsy(text(u):find("Second turn reasoning one"))
  end)

  it("flips the option's default", function()
    local u = ui("rb.opt.ui.transcript.roles = { thinking = { collapsed = false } }")
    finished(u)
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("<C-o>")
    assert.falsy(text(u):find("First line of the reasoning"))
    assert.matches(text(u), "Thinking  Last reasoning line%.")
  end)

  it("works from normal mode and leaves the mode alone", function()
    local u = ui()
    finished(u)
    u:press("<Esc>")
    assert.equal("normal", u:frame().state.mode)
    u:press("<C-o>")
    assert.equal("normal", u:frame().state.mode)
    assert.matches(text(u), "First line of the reasoning%.")
  end)

  it("lets one block override the toggle until the next flip", function()
    local u = ui()
    finished(u)
    u:press("<Esc>")
    u:press("gg")
    u:press("j")
    u:press("za")
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("<C-o>")
    -- The flip drops the block's own fold: everything follows it, open.
    assert.matches(text(u), "First line of the reasoning%.")
    u:press("za")
    assert.falsy(text(u):find("First line of the reasoning"))
    u:press("<C-o>")
    assert.falsy(text(u):find("First line of the reasoning"))
  end)
end)
